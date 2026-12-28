//! Whole-sensor images are only for editing the recording crop.

use super::*;

fn cropped(incidents: Vec<Incident>) -> Rig {
    let mut rig = live::configured("port = 0\nframe_rate_hz = 20");
    // Keep even the whole sensor small enough for a real replacement pool.
    let mut found = inventory();
    let state = found.cameras[0].state.as_mut().unwrap();
    state.settings.width = Ok(160);
    state.settings.height = Ok(120);
    state.ranges.width.as_mut().unwrap().highest = 160.0;
    state.ranges.height.as_mut().unwrap().highest = 120.0;
    state.ranges.offset_x.as_mut().unwrap().highest = 159.0;
    state.ranges.offset_y.as_mut().unwrap().highest = 119.0;
    rig.script.inventory = Some(found);
    rig.reopen(Script {
        pace: Pace::RealTime,
        incidents,
        ..Script::default()
    });
    rig.reopen(Script {
        pace: Pace::RealTime,
        ..Script::default()
    });
    rig
}

fn images(rig: &Rig, width: u32, height: u32) -> Value {
    let mut page = live::watch(rig);
    let (header, files) = page.images();
    assert_eq!(files.len(), 2);
    let cameras = &header["cameras"];
    assert_eq!(
        cameras[0]["region"],
        json!({"x":0,"y":0,"width":width,"height":height})
    );
    assert_eq!(
        cameras[1]["region"],
        json!({"x":0,"y":0,"width":80,"height":60})
    );
    // The state publication can lag behind the first restored image.
    live::until(&mut page, "tuning");
    header["generation"].clone()
}

fn unchanged(status: &Value, original: &Value) {
    assert_eq!(status["phase"], "Unlocked");
    assert_eq!(status["revision"], 0);
    for field in ["saved", "applied", "draft"] {
        assert_eq!(status[field], *original, "{field}");
    }
}

struct Edit {
    tab: Operator,
    original: Value,
    generation: Value,
}

impl Edit {
    fn start(rig: &Rig, child: &mut Child, screen: &mut File) -> Self {
        let tab = Operator::claim(rig);
        tab.send("unlock");
        let original = tab.completed("unlock")["applied"].clone();
        assert_eq!(original["frame_rate_hz"], 125.0);
        assert_eq!(
            original["cameras"]["camera1"]["roi"],
            json!([16.0, 32.0, 80.0, 60.0])
        );
        tab.post("edit-region", json!({"edit-region": "camera1"}));
        rig.wait_for_event(child, "tuning-roi-context", 1);
        let status = tab.completed("edit-region");
        assert_eq!(status["cameras"]["state"], "Previewing");
        assert_eq!(status["cameras"]["camera"], "camera1");
        unchanged(&status, &original);
        let generation = images(rig, 160, 120);
        assert_ne!(generation, "1");
        try_while_disabled(rig, screen, 1);
        Self {
            tab,
            original,
            generation,
        }
    }

    fn restored(&self, rig: &Rig, screen: &mut File, status: &Value) {
        assert_eq!(status["cameras"]["state"], "Verified");
        unchanged(status, &self.original);
        assert_ne!(images(rig, 80, 60), self.generation);
        try_while_disabled(rig, screen, 2);
    }
}

fn history(rig: &Rig, log: &[Value]) {
    assert!(
        !rig.session
            .run_directory()
            .join("effective-session-0001.toml")
            .exists()
    );
    assert!(events(log, "configuration-applied").is_empty());
    assert!(events(log, "preview-failure").is_empty());
    assert!(log.iter().all(|e| e["configuration_revision"] == 0));
    let context = one(log, "tuning-roi-context");
    assert_eq!(context["acquisition_index"], 2);
    assert_eq!(context["camera_id"], "synthetic-1");
    let starts = events(log, "startup");
    let mut expected = starts[0]["resolved_configuration"].clone();
    assert_eq!(expected["camera1"]["roi"], json!([16, 32, 80, 60]));
    assert_eq!(expected["hardware"]["frame_rate_hz"], 125.0);
    expected["camera1"]["roi"] = json!([0, 0, 160, 120]);
    expected["hardware"]["frame_rate_hz"] = json!(20.0);
    assert_eq!(context["temporary_configuration"], expected);

    // Two Mono8 images per page-aligned slot. Only the disarmed preview
    // drops the 36 segment slots. Both normal return and recovery need them.
    let stopped = events(log, "acquisition-stopped");
    let bytes = |index: usize| stopped[index]["preallocated_image_bytes"].as_u64().unwrap();
    let slot = |pixels: u64| (pixels + 80 * 60).next_multiple_of(4096);
    assert_eq!(bytes(0), (36 + 4 + 4) * slot(80 * 60));
    assert_eq!(bytes(1), (4 + 4) * slot(160 * 120));
    assert_eq!(bytes(2), bytes(0));

    let hardware = events(log, "hardware-configuration");
    assert_eq!(hardware.len(), starts.len() + 1);
    assert_eq!(hardware[1]["acquisition_index"], 2);
    assert_eq!(
        hardware[1]["cameras"]["synthetic-1"]["camera"]["roi"],
        expected["camera1"]["roi"]
    );
    for (index, startup) in starts.iter().enumerate().skip(1) {
        assert_eq!(startup["acquisition_index"], index + 2);
        for field in [
            "configuration_sha256",
            "effective_configuration_path",
            "resolved_configuration",
        ] {
            assert_eq!(startup[field], starts[0][field], "{field}");
        }
        assert_eq!(hardware[index + 1]["cameras"], hardware[0]["cameras"]);
    }
    let requests = events(log, "request");
    for (index, request) in requests[..2].iter().enumerate() {
        assert_eq!(request["decision"], "tuning");
        assert_eq!(request["acquisition_index"], index + 2);
    }
}

#[test]
#[ignore = "needs a Chromium"]
fn live_sidebar_stages_a_full_sensor_crop_and_restores_without_applying() {
    let rig = cropped(vec![]);
    let mut tab = crate::chromium::Chromium::start();
    let (_screen, _terminal, mut recorder, _) = rig.guarded_keyboard(None);
    let port = live::port(&rig);
    tab.open(&format!("http://127.0.0.1:{port}/#settings"));
    tab.run(
        "window.button = id => document.getElementById(id);
         window.widthField = () => document.getElementsByName('camera1.roi.width')[0]; 0",
    );
    let click = |tab: &mut crate::chromium::Chromium, id: &str| {
        tab.wait_for(&format!(
            "!button('{id}').hidden && !button('{id}').disabled"
        ));
        tab.run(&format!("button('{id}').click()"));
    };
    tab.wait_for("button('phase').textContent === 'Locked'");
    click(&mut tab, "claim");
    click(&mut tab, "unlock");
    tab.wait_for("!button('edit-region').disabled");
    // A restart would cancel an unconfirmed selection and reopen on
    // the previous camera. Try both directions before the debounce.
    for camera in ["camera2", "camera1"] {
        assert_eq!(
            tab.run(&format!(
                "(() => {{
                    const choice = button('settings-camera');
                    choice.value = '{camera}';
                    choice.dispatchEvent(new Event('change'));
                    return button('edit-region').disabled;
                }})()"
            )),
            true
        );
        tab.wait_for("!button('edit-region').disabled");
        assert_eq!(
            page::get(port, "/api/state").json()["viewport"]["camera"],
            camera
        );
    }
    click(&mut tab, "edit-region");
    rig.wait_for_event(recorder.child(), "tuning-roi-context", 1);
    tab.wait_for(
        "button('verification').textContent.includes('Previewing camera1')
         && button('region').hasAttribute('data-editable')",
    );
    assert_eq!(tab.run("widthField().value"), "80");
    let area = tab.run(
        "(() => {
            const canvas = button('region');
            canvas.scrollIntoView({block:'center'});
            const {x,y,width,height} = canvas.getBoundingClientRect();
            return [x,y,width,height];
         })()",
    );
    let [x, y, width, height] = [0, 1, 2, 3].map(|i: usize| area[i].as_f64().unwrap());
    tab.drag(
        [x + 0.2 * width, y + 0.2 * height],
        [x + 0.8 * width, y + 0.8 * height],
    );
    assert_eq!(tab.run("widthField().value"), "96");
    click(&mut tab, "stage-edits");
    tab.wait_for("!button('end-region-edit').disabled");
    assert_eq!(
        tab.run("button('apply').disabled && button('lock').disabled"),
        true
    );
    click(&mut tab, "end-region-edit");
    rig.wait_for_event(recorder.child(), "startup", 2);
    tab.wait_for(
        "button('verification').textContent.includes('Revision 0 · Verified')
         && !button('apply').disabled && button('region').hasAttribute('data-editable')",
    );
    assert_eq!(tab.run("widthField().value"), "96");
    assert_eq!(tab.run("button('lock').disabled"), true);
    let status = page::get(port, "/api/tuning").json();
    assert_eq!(
        status["applied"]["cameras"]["camera1"]["roi"],
        json!([16.0, 32.0, 80.0, 60.0])
    );
    assert_eq!(status["draft"]["cameras"]["camera1"]["roi"][2], 96.0);
    signal(recorder.child(), Signal::INT);
    let last = rig.finish(recorder.into_child(), 0);
    assert_eq!(last["summary"]["accepted"], 0);
    let log = rig.log();
    assert!(events(&log, "configuration-applied").is_empty());
    assert!(events(&log, "tuning-locked").is_empty());
}

#[test]
fn ending_region_edit_restores_the_crop_and_lock_starts_a_fresh_recording() {
    let rig = cropped(vec![]);
    let (mut screen, _terminal, mut recorder, _) = rig.guarded_keyboard(None);
    let original = fs::read(&rig.session.config).unwrap();
    let edit = Edit::start(&rig, recorder.child(), &mut screen);
    edit.tab.send("end-region-edit");
    rig.wait_for_event(recorder.child(), "startup", 2);
    edit.restored(&rig, &mut screen, &edit.tab.completed("end-region-edit"));

    edit.tab.send("lock");
    edit.tab.wait("lock", |s| s["phase"] == "Locked");
    press(&mut screen);
    wait_for(&rig.session, "capacity-released");
    signal(recorder.child(), Signal::INT);
    let last = rig.finish(recorder.into_child(), 0);
    assert_eq!(last["summary"]["saved_valid"], 1);
    assert_eq!(last["summary"]["rejected"], 2);
    assert_eq!(rig.board().calls(Step::RaiseAcknowledgement), 1);
    assert_eq!(fs::read(&rig.session.config).unwrap(), original);
    let log = rig.log();
    history(&rig, &log);
    assert_eq!(events(&log, "startup").len(), 3);
    let saved = one(&log, "writer-complete");
    assert_eq!(saved["capture_acquisition_index"], 4);
    // Lock resets frame IDs, but not the pulse count of the third open.
    let stopped = events(&log, "acquisition-stopped")[2];
    let pulses = stopped["frame_ids"]["synthetic-1"].as_u64().unwrap();
    check_window_after(saved["path"].as_str().unwrap(), (2 << 24) + pulses, None);
    assert_eq!(rig.inspect()["outcome"], "complete");
}

#[test]
fn loss_during_region_edit_recovers_the_crop_with_recording_disabled() {
    let rig = cropped(vec![Incident::CorruptImage {
        camera: CameraName::ALL[0],
        pulse: 80,
    }]);
    let (mut screen, _terminal, mut recorder, _) = rig.guarded_keyboard(None);
    let edit = Edit::start(&rig, recorder.child(), &mut screen);
    rig.wait_for_event(recorder.child(), "recovery-complete", 1);
    let status = edit
        .tab
        .wait("edit-region", |s| s["cameras"]["state"] == "Verified");
    edit.restored(&rig, &mut screen, &status);
    signal(recorder.child(), Signal::INT);
    let last = rig.finish(recorder.into_child(), 0);
    assert_eq!(last["summary"]["accepted"], 0);
    assert_eq!(last["summary"]["rejected"], 2);
    assert_eq!(rig.board().calls(Step::RaiseAcknowledgement), 0);
    let log = rig.log();
    history(&rig, &log);
    assert_eq!(events(&log, "startup").len(), 2);
    assert!(events(&log, "tuning-locked").is_empty());
    assert_eq!(one(&log, "recovery-started")["acquisition_index"], 2);
    let complete = one(&log, "recovery-complete");
    assert_eq!(complete["acquisition_index"], 3);
    assert_eq!(complete["trigger_gate_open"], false);
    assert_eq!(complete["trigger_eligible"], false);
    assert_eq!(rig.inspect()["outcome"], "explained");
}
