//! The record command with a separate camera process and real recording files.

use super::*;
use cam_recorder_camera_simulation::{DifferentSetting, Incident, Pace, Setting, sample};
use cam_recorder_model::CameraName;
use cam_recorder_recording::{Recording, Samples};

impl Rig {
    fn recording() -> Self {
        let mut rig = Self::new();
        rig.script.pace = Pace::RealTime;
        rig.session.change("800, 600", "80, 60");
        rig.session.change("frames = 40", "frames = 4");
        rig.session.change("frames = 85", "frames = 32");
        rig
    }

    fn trigger(&mut self) {
        self.script.front_input = vec![(Duration::from_millis(500), true)];
    }

    fn start(&self) -> Child {
        let mut command = start("", &self.session);
        self.configure(&mut command);
        self.spawn(command)
    }

    fn spawn(&self, mut command: Command) -> Child {
        let file = |name| File::create(self.session.directory.path().join(name)).unwrap();
        command
            .stdout(file("stdout"))
            .stderr(file("stderr"))
            .spawn()
            .unwrap()
    }

    fn output(&self, name: &str) -> String {
        fs::read_to_string(self.session.directory.path().join(name)).unwrap()
    }

    fn finish(&self, child: Child, code: i32) -> Value {
        let status = end_of(child);
        assert_eq!(
            status.code(),
            Some(code),
            "{}\n{}",
            self.output("stderr"),
            self.output("stdout")
        );
        assert!(self.board().is_safe(), "{:?}", self.board());
        let shown = lines(self.output("stdout").as_bytes());
        let last = shown.last().unwrap();
        assert_eq!(last["exit_code"], code);
        last.clone()
    }

    fn log(&self) -> Vec<Value> {
        lines(&fs::read(self.session.run_directory().join("runtime.jsonl")).unwrap())
    }

    fn inspect(&self) -> Value {
        let directory = self.session.run_directory();
        let (code, shown, error) = self.run(&["inspect", directory.to_str().unwrap(), "--json"]);
        assert_eq!(code, 0, "{shown}\n{error}");
        serde_json::from_str(&shown).unwrap()
    }
}

fn one<'a>(log: &'a [Value], name: &str) -> &'a Value {
    log.iter()
        .find(|line| line["event"] == name)
        .unwrap_or_else(|| panic!("no {name} in {log:?}"))
}

/// The first bytes carry the pulse number. Compare both cameras with the same
/// consecutive pulses, including the rest of every row.
fn check_images(path: &str) {
    let file = Recording::open(path.as_ref()).unwrap();
    assert!(file.is_published());
    assert_eq!(file.contents().valid(), Some(true));
    let cameras = &file.contents().cameras;
    assert_eq!(cameras.len(), 2);
    let mut first = None;
    for (index, camera) in cameras.iter().enumerate() {
        let name: CameraName = camera.name.parse().unwrap();
        let images = camera.stored_images.as_ref().unwrap();
        assert_eq!(images.count, 36);
        for at in 0..images.count {
            let Samples::Eight(data) = file.read_image(index, at).unwrap() else {
                panic!("expected Mono8")
            };
            let pulse = *first
                .get_or_insert_with(|| u32::from_le_bytes(data[1..5].try_into().unwrap()) as u64)
                + at;
            let format = camera.pixel_format().unwrap();
            assert_eq!(data.len(), 80 * 60);
            for (i, &byte) in data.iter().enumerate() {
                assert_eq!(u16::from(byte), sample(name, pulse, i % 80, i / 80, format));
            }
        }
    }
}

#[test]
fn record_uses_readback_and_inspect_confirms_every_recording() {
    let mut rig = Rig::recording();
    rig.trigger();
    rig.script.different_settings.push(DifferentSetting {
        camera: CameraName::ALL[0],
        setting: Setting::Gain,
        value: 0.0005,
    });
    let child = rig.start();
    wait_for(&rig.session, "request");
    signal(&child, Signal::INT);
    let last = rig.finish(child, 0);
    assert_eq!(last["event"], "finished");
    assert_eq!(last["summary"]["saved_valid"], 1);
    check_images(last["artifact_paths"][0].as_str().unwrap());
    let log = rig.log();
    assert_eq!(log[0]["event"], "session-start");
    assert_eq!(log.last().unwrap()["event"], "shutdown-complete");
    let startup = one(&log, "startup");
    assert_ne!(
        startup["configuration_sha256"],
        startup["requested_configuration_sha256"]
    );
    let cameras = &one(&log, "hardware-configuration")["cameras"];
    assert_eq!(cameras["synthetic-1"]["camera"]["gain"], 0.0005);
    for id in ["synthetic-1", "synthetic-2"] {
        assert!(
            cameras[id]["camera"]["maximum_acquisition_rate_hz"]
                .as_f64()
                .unwrap()
                > 125.
        );
    }
    let report = rig.inspect();
    assert_eq!(report["outcome"], "complete", "{report}");
}

#[test]
fn record_logs_link_errors_without_spoiling_images() {
    let mut rig = Rig::recording();
    rig.script.incidents.push(Incident::LinkErrors {
        camera: CameraName::ALL[0],
        per_pulse: 1,
    });
    rig.trigger();
    let child = rig.start();
    wait_for(&rig.session, "writer-complete");
    signal(&child, Signal::INT);
    rig.finish(child, 0);
    assert!(
        rig.log()
            .iter()
            .any(|entry| entry["event"] == "notice" && entry.to_string().contains("connection"))
    );
    let report = rig.inspect();
    assert!(report.to_string().contains("connection"), "{report}");
}

#[test]
fn neither_input_can_request_a_recording_when_both_are_disabled() {
    let mut rig = Rig::recording();
    rig.session
        .change("front_gpio_enabled = true", "front_gpio_enabled = false");
    rig.script
        .faults
        .push(PlannedFault::new(Step::ReadFrontInput, Fault::Crash));
    rig.trigger();
    let child = rig.start();
    wait_for_all(&rig.session, "camera-timing", 2);
    signal(&child, Signal::TERM);
    let last = rig.finish(child, 0);
    assert_eq!(last["summary"]["accepted"], 0);
    assert_eq!(last["summary"]["rejected"], 0);
    assert!(last["run_directory"].is_null(), "{last}");
    let runs = rig.session.directory.path().join("recordings");
    assert_eq!(fs::read_dir(runs).unwrap().count(), 0);
    assert!(!rig.board().has_begun(Step::RaiseAcknowledgement));
}

fn failed_capture(fault: Fault) {
    let mut rig = Rig::recording();
    rig.script.faults.push(PlannedFault::new(
        Step::TakeImage {
            camera: CameraName::ALL[0],
            pulse: 30,
        },
        fault,
    ));
    let last = rig.finish(rig.start(), 1);
    assert_eq!(last["code"], "acquisition_failed", "{last}");
    assert!(
        rig.output("stderr")
            .contains("Automatic recovery is not available")
    );
    let log = rig.log();
    assert_eq!(log.last().unwrap()["event"], "shutdown-complete");
    assert_eq!(one(&log, "failure")["error_type"], "acquisition");
    assert!(one(&log, "integrity-fault")["reason"].is_string());
}

#[test]
fn a_camera_thread_panic_is_logged_before_shutdown() {
    failed_capture(Fault::Panic);
}

#[test]
fn a_failed_capture_is_logged_before_shutdown() {
    failed_capture(Fault::Fail("image unavailable".into()));
}
