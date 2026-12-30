//! The record command with a separate camera process and real recording files.

mod lifetime;
#[path = "live.rs"]
mod live;
mod recovery;
mod tuning;

use super::*;
use cam_recorder_camera_simulation::{DifferentSetting, Incident, Pace, Setting, sample};
use cam_recorder_model::CameraName;
use cam_recorder_recording::{CompletionState, Compression, Recording, Samples};
use rustix::{
    event::{PollFd, PollFlags, poll},
    fs::{fcntl_getfl, fcntl_setfl},
    io::Errno,
};

/// Reap the simulated recorder even if the terminal handshake or a browser
/// assertion fails. Only hand it off to the caller for a normal shutdown.
struct Recorder(Option<Child>);

impl Recorder {
    fn child(&mut self) -> &mut Child {
        self.0.as_mut().unwrap()
    }

    fn into_child(mut self) -> Child {
        self.0.take().unwrap()
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Rig {
    fn recording() -> Self {
        let mut rig = Self::new();
        rig.script.pace = Pace::RealTime;
        rig.session.change("800, 600", "80, 60");
        rig.session.change("frames = 40", "frames = 4");
        rig.session.change("frames = 85", "frames = 32");
        rig
    }

    /// Keep a non-first camera name even when it is the only one selected.
    fn select_one_camera(&self) {
        self.session.change("[camera1]", "[camera4]");
        self.session
            .change("[camera2]\nhardware_id = \"synthetic-2\"\n", "");
    }

    fn without_recovery(&self) {
        self.session.change(
            "recording_capacity = 1",
            "recording_capacity = 1\nauto_recovery = false",
        );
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

    fn diagnostics(&self, board: &Board) -> String {
        format!(
            "{board:?}\nstderr: {}\nstdout: {}",
            self.output("stderr"),
            self.output("stdout")
        )
    }

    fn finish(&self, child: Child, code: i32) -> Value {
        let status = end_of(child);
        let board = self.board();
        assert_eq!(status.code(), Some(code), "{}", self.diagnostics(&board));
        assert!(board.is_safe(), "{}", self.diagnostics(&board));
        let shown = lines(self.output("stdout").as_bytes());
        let last = shown.last().unwrap_or_else(|| {
            panic!(
                "missing final event ({status})\n{}",
                self.diagnostics(&board)
            )
        });
        assert_eq!(last["exit_code"], code, "{}", self.diagnostics(&board));
        last.clone()
    }

    fn log(&self) -> Vec<Value> {
        lines(&fs::read(self.session.run_directory().join("runtime.jsonl")).unwrap())
    }

    fn inspect(&self) -> Value {
        self.inspect_with_code(0)
    }

    fn inspect_with_code(&self, expected: i32) -> Value {
        let directory = self.session.run_directory();
        let (code, shown, error) = self.run(&["inspect", directory.to_str().unwrap(), "--json"]);
        assert_eq!(code, expected, "{shown}\n{error}");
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
    check_window(path, 0, None);
}

fn check_window(path: &str, previous_opens: u8, cut: Option<&Value>) -> Recording {
    check_window_after(path, u64::from(previous_opens) << 24, cut)
}

fn check_window_after(path: &str, pulse_offset: u64, cut: Option<&Value>) -> Recording {
    check_stored_window(path, pulse_offset, cut, 2)
}

fn check_stored_window(
    path: &str,
    pulse_offset: u64,
    cut: Option<&Value>,
    camera_count: usize,
) -> Recording {
    let file = Recording::open(path.as_ref()).unwrap();
    assert_eq!(file.is_published(), cut.is_none());
    assert_eq!(file.contents().valid(), Some(cut.is_none()));
    assert_eq!(file.contents().capture_complete(), Some(cut.is_none()));
    let cameras = &file.contents().cameras;
    assert_eq!(cameras.len(), camera_count);
    let mut first = None;
    for (index, camera) in cameras.iter().enumerate() {
        let name: CameraName = camera.name.parse().unwrap();
        let images = camera.stored_images.as_ref().unwrap();
        if let Some(counts) = cut {
            let id = camera.hardware_id.as_deref().unwrap();
            assert_eq!(counts[id], images.count);
            assert!((4..36).contains(&images.count));
        } else {
            assert_eq!(images.count, 36);
        }
        for at in 0..images.count {
            let Samples::Eight(data) = file.read_image(index, at).unwrap() else {
                panic!("expected Mono8")
            };
            let frame = camera.frame_ids.as_ref().unwrap()[at as usize];
            let expected = *first.get_or_insert(frame) + at;
            assert_eq!(frame, expected);
            let pulse = expected + pulse_offset;
            let format = camera.pixel_format().unwrap();
            assert_eq!(data.len(), 80 * 60);
            for (i, &byte) in data.iter().enumerate() {
                assert_eq!(u16::from(byte), sample(name, pulse, i % 80, i / 80, format));
            }
        }
    }
    file
}

#[test]
fn recording_checks_the_inventory_and_configures_without_reopening_the_board() {
    let rig = Rig::recording();
    let child = rig.start();
    wait_for(&rig.session, "trigger-eligibility");
    signal(&child, Signal::INT);
    rig.finish(child, 0);
    let board = rig.board();
    assert_eq!(board.calls(Step::Discover), 1);
    assert_eq!(board.calls(Step::Open), 1);
    assert_eq!(board.calls(Step::MakeSafe), 1, "{board:?}");
    assert!(board.closed);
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
    let file = check_window(last["artifact_paths"][0].as_str().unwrap(), 0, None);
    for camera in &file.contents().cameras {
        let images = camera.stored_images.as_ref().unwrap();
        assert_eq!(
            images.compression,
            Some(Compression::Gzip { level: Some(1) })
        );
        assert!(images.shuffled && images.checksums);
    }
    let log = rig.log();
    assert_eq!(log[0]["event"], "session-start");
    assert_eq!(log.last().unwrap()["event"], "shutdown-complete");
    let startup = one(&log, "startup");
    let cpus = startup["machine"]["cpu_count"].as_u64().unwrap_or(1);
    assert_eq!(startup["writer_helpers_per_worker"], (cpus / 2).clamp(1, 6));
    let timing = log
        .iter()
        .rev()
        .find(|row| row["event"] == "camera-timing")
        .unwrap();
    let delivery = &timing["delivery"];
    let groups = delivery["groups"].as_u64().unwrap();
    assert!((1..=256).contains(&groups));
    for field in ["copy", "slot", "backlog"] {
        let duration = &delivery[field];
        let p50 = duration["p50_ns"].as_u64().unwrap();
        let p99 = duration["p99_ns"].as_u64().unwrap();
        assert!(p50 <= p99 && p99 <= duration["max_ns"].as_u64().unwrap());
        assert!(duration["late"].as_u64().unwrap() <= groups);
    }
    assert!(delivery["copy"]["max_ns"].as_u64().unwrap() > 0);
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
    let announced = one(&log, "writer-start")["monotonic_ns"].as_u64().unwrap();
    let saved = one(&log, "writer-complete");
    let timing: cam_recorder_events::WriterTiming =
        serde_json::from_value(saved["timing"].clone()).unwrap();
    let started = timing.worker_started_ns.0;
    assert!(announced + timing.queue_wait_ns <= started);
    let stored = started + timing.initial_store_ns;
    assert!(saved["timing"].get("rewrite_ns").is_none());
    let finished = stored + timing.publication_wait_ns + timing.publication_ns;
    assert!(finished <= saved["monotonic_ns"].as_u64().unwrap());
    let store = timing.store;
    assert!(store.compression_helpers > 0);
    assert!(store.verify_incomplete_helpers > 0 && store.verify_complete_helpers > 0);
    let verified = store.verify_incomplete_ns + store.verify_complete_ns;
    assert!(store.image_stage_ns + verified + store.sync_ns <= timing.initial_store_ns);
    assert!(store.chunk_write_ns <= store.image_stage_ns);
    let report = rig.inspect();
    assert_eq!(report["outcome"], "complete", "{report}");
}

#[test]
fn one_camera_can_record_a_gpio_request_without_a_second_device() {
    let mut rig = Rig::recording();
    let mut found = inventory();
    found.cameras.truncate(1);
    rig.script.inventory = Some(found);

    // Losing the second configured camera must never select the first on its own.
    rig.refused(3, "camera2 is not connected");
    assert!(rig.board().is_safe());
    assert_eq!(rig.board().calls(Step::StartTriggers), 0);

    rig.select_one_camera();
    let (code, reasons, failed) = rig.check();
    assert_eq!(code, 0, "{reasons} {failed:?}");
    rig.trigger();
    let recorder = Recorder(Some(rig.start()));
    wait_for(&rig.session, "capacity-released");
    let child = recorder.into_child();
    signal(&child, Signal::INT);
    let last = rig.finish(child, 0);
    assert_eq!(last["summary"]["saved_valid"], 1);
    assert_eq!(rig.board().calls(Step::RaiseAcknowledgement), 1);
    let file = check_stored_window(last["artifact_paths"][0].as_str().unwrap(), 0, None, 1);
    let camera = &file.contents().cameras[0];
    assert_eq!(camera.name, "camera4");
    assert_eq!(camera.hardware_id.as_deref(), Some("synthetic-1"));
    assert_eq!(rig.inspect()["outcome"], "complete");
}

#[test]
fn one_camera_still_detects_a_skipped_pulse_with_consecutive_frame_numbers() {
    let mut rig = Rig::recording();
    rig.select_one_camera();
    rig.without_recovery();
    rig.script.incidents.push(Incident::SkippedPulse {
        camera: CameraName::Camera4,
        pulse: 30,
    });
    let last = rig.finish(rig.start(), 1);
    assert_eq!(last["code"], "acquisition_failed", "{last}");
    assert_eq!(rig.board().calls(Step::RaiseAcknowledgement), 0);
    let log = rig.log();
    assert!(one(&log, "integrity-fault")["reason"].is_string());
    assert_eq!(
        one(&log, "shutdown-complete")["frame_triggers_stopped"],
        true
    );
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
    let is_panic = fault == Fault::Panic;
    let mut rig = Rig::recording();
    rig.without_recovery();
    rig.script.faults.push(PlannedFault::new(
        Step::TakeImage {
            camera: CameraName::ALL[0],
            pulse: 30,
        },
        fault,
    ));
    let last = rig.finish(rig.start(), 1);
    assert_eq!(last["code"], "acquisition_failed", "{last}");
    let log = rig.log();
    assert!(!log.iter().any(|entry| entry["event"] == "recovery-started"));
    assert_eq!(rig.board().calls(Step::Open), 1);
    assert_eq!(log.last().unwrap()["event"], "shutdown-complete");
    assert_eq!(one(&log, "failure")["error_type"], "acquisition");
    assert!(one(&log, "integrity-fault")["reason"].is_string());
    if is_panic {
        assert!(
            log.iter()
                .any(|entry| entry.to_string().contains("panicked")),
            "{log:?}"
        );
    }
}

#[test]
fn a_camera_thread_panic_is_logged_before_shutdown() {
    failed_capture(Fault::Panic);
}

#[test]
fn a_failed_capture_is_logged_before_shutdown() {
    failed_capture(Fault::Fail("image unavailable".into()));
}

#[test]
fn a_failed_camera_close_keeps_its_own_diagnostics_after_a_capture_fault() {
    let mut rig = Rig::recording();
    rig.without_recovery();
    let image = Step::TakeImage {
        camera: CameraName::ALL[0],
        pulse: 30,
    };
    rig.script.faults = vec![
        PlannedFault::new(image, Fault::Print(50)),
        PlannedFault::new(image, Fault::Fail("image unavailable".into())),
        PlannedFault::new(Step::Close, Fault::Slow(Duration::from_millis(600))),
        PlannedFault::new(Step::Close, Fault::Print(50)),
        PlannedFault::new(Step::Close, Fault::Fail("camera release failed".into())),
    ];
    let last = rig.finish(rig.start(), 3);
    assert_eq!(last["code"], "hardware_unavailable");
    let errors = rig.output("stderr");
    // The two time windows overlap. Show each line once.
    assert_eq!(errors.matches("Camera program: vvv").count(), 4, "{errors}");
}

/// Nobody should look for a problem with closing the cameras.
#[test]
fn a_failed_start_is_not_called_a_failed_shutdown() {
    let mut rig = Rig::recording();
    rig.script
        .faults
        .push(PlannedFault::new(Step::StartTriggers, Fault::Print(50)));
    let fault = Fault::Fail("synthetic".into());
    rig.script
        .faults
        .push(PlannedFault::new(Step::StartTriggers, fault));
    let last = rig.finish(rig.start(), 3);
    assert_eq!(last["code"], "hardware_unavailable", "{last}");
    let errors = rig.output("stderr");
    assert_eq!(errors.matches("Camera program: vvv").count(), 2, "{errors}");
    let told = "Hardware initialization failed: The cameras cannot be started";
    assert!(errors.contains(told), "{errors}");
}

impl Rig {
    fn with_stall(&self, command: Command, what: &str) -> Child {
        self.spawn(self.stalled_command(command, what))
    }

    fn stalled_command(&self, mut command: Command, what: &str) -> Command {
        self.configure(&mut command);
        let waiting = self.session.directory.path().join("waiting");
        command
            .env("LD_PRELOAD", record::stalled_library(&self.session))
            .env("STALLED", what)
            .env("WAITING", &waiting);
        command
    }

    fn stall(&self, command: Command, what: &str) -> Child {
        let waiting = self.session.directory.path().join("waiting");
        let mut child = self.with_stall(command, what);
        let deadline = Instant::now() + Duration::from_secs(12);
        while !waiting.exists() {
            if child.try_wait().unwrap().is_some() || Instant::now() > deadline {
                let _ = child.kill();
                child.wait().unwrap();
                panic!(
                    "no stall at {what}: {} {}",
                    self.output("stderr"),
                    self.output("stdout")
                );
            }
            thread::sleep(Duration::from_millis(5));
        }
        child
    }
}

#[test]
fn a_delayed_board_check_refuses_before_discovery_and_explains_the_timeout() {
    let rig = Rig::recording();
    let command = rig.stalled_command(rig.record(), "board check");
    let output = rig.refused_before_survey(command, "no answer within one second");
    assert!(rig.session.directory.path().join("waiting").exists());
    let last = lines(&output.stdout).pop().unwrap();
    assert_eq!(last["code"], "discovery_failed", "{output:?}");
    assert!(
        text(&output.stderr).contains("Check the system load"),
        "{output:?}"
    );
}

#[test]
fn late_status_workers_deliver_the_only_event_of_a_refusal_once() {
    // Delay the workers before they run, beyond all three quarter-second
    // waits for the final error and the ends of the streams. Both pipes
    // have readers and are empty, and there is no session log to consult.
    let rig = Rig::recording();
    rig.session
        .change("frame_rate_hz = 125", "frame_rate_hz = 1250");
    let command = rig.stalled_command(rig.record(), "late status");
    let before = rig.board();
    let output = rig.refused_command(command, 2, &["exposure"]);
    assert!(rig.session.directory.path().join("waiting").exists());
    assert_eq!(rig.board(), before);
    let events = lines(&output.stdout);
    assert_eq!(events.len(), 1, "{output:?}");
    assert!(events[0].get("stderr_incomplete").is_none(), "{output:?}");
}

#[test]
fn a_stalled_status_pipe_does_not_delay_images_or_the_stop() {
    let mut rig = Rig::recording();
    rig.trigger();
    let (_reader, stdout) = full_pipe();
    let mut command = start("", &rig.session);
    rig.configure(&mut command);
    let child = command
        .stdout(stdout)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for(&rig.session, "request");
    signal(&child, Signal::INT);
    assert!(end_of(child).success());
    assert!(rig.board().is_safe());
    check_images(one(&rig.log(), "writer-complete")["path"].as_str().unwrap());
    assert_eq!(rig.inspect()["outcome"], "complete");
}

impl Rig {
    fn wait_for_message(&self, message: &str, child: &mut Child) {
        self.wait_for_log(child, message, 1, Duration::from_secs(8));
    }

    fn wait_for_log(&self, child: &mut Child, message: &str, count: usize, limit: Duration) {
        let start = Instant::now();
        let log = self.session.run_directory().join("runtime.jsonl");
        let interval = (limit / 1000).min(Duration::from_millis(25));
        while fs::read_to_string(&log).unwrap().matches(message).count() < count {
            if child.try_wait().unwrap().is_some() || start.elapsed() > limit {
                let _ = child.kill();
                child.wait().unwrap();
                let events = fs::read_to_string(&log).unwrap_or_default();
                let tail: Vec<_> = events
                    .lines()
                    .rev()
                    .filter(|line| {
                        !line.contains("camera-timing") && !line.contains("integrity-counters")
                    })
                    .take(32)
                    .collect();
                panic!(
                    "missing {message}: {}\nLatest events: {tail:#?}",
                    self.output("stderr")
                );
            }
            thread::sleep(interval);
        }
    }

    fn give_up(&self, mut child: Child) -> Child {
        signal(&child, Signal::INT);
        self.wait_for_message("Ctrl+C again", &mut child);
        thread::sleep(Duration::from_secs(1));
        signal(&child, Signal::INT);
        child
    }
}

#[test]
fn a_double_press_during_close_and_one_press_during_saving_keep_the_recording() {
    let mut rig = Rig::recording();
    rig.trigger();
    rig.script.faults.push(PlannedFault::new(
        Step::Close,
        Fault::Slow(Duration::from_millis(500)),
    ));
    let mut child = rig.with_stall(start("", &rig.session), "wait for release");
    wait_for(&rig.session, "writer-start");
    signal(&child, Signal::INT);
    rig.wait_on_board(|b| b.has_begun(Step::Close));
    signal(&child, Signal::INT);
    rig.wait_for_message("Saving 1 recording", &mut child);
    thread::sleep(Duration::from_secs(1));
    signal(&child, Signal::INT);
    rig.wait_for_message("Ctrl+C again", &mut child);
    signal(&child, Signal::TERM);
    signal(&child, Signal::HUP);
    wait_for_all(&rig.session, "publication-monitor", 4);
    fs::write(rig.session.directory.path().join("waiting"), "").unwrap();
    let last = rig.finish(child, 0);
    check_images(last["artifact_paths"][0].as_str().unwrap());
}

#[test]
fn ctrl_c_after_a_fault_keeps_the_accepted_recording() {
    let mut rig = Rig::recording();
    rig.without_recovery();
    rig.trigger();
    rig.script.faults.push(PlannedFault::new(
        Step::TakeImage {
            camera: CameraName::ALL[0],
            pulse: 200,
        },
        Fault::Fail("camera failed after the recording".into()),
    ));
    let mut child = rig.with_stall(start("", &rig.session), "wait for release");
    wait_for(&rig.session, "publication-monitor");
    signal(&child, Signal::INT);
    rig.wait_for_message("Ctrl+C again", &mut child);
    fs::write(rig.session.directory.path().join("waiting"), "").unwrap();
    let last = rig.finish(child, 1);
    assert_eq!(last["summary"]["saved_valid"], 1, "{last}");
}

#[test]
fn ctrl_c_cannot_confirm_a_prompt_stuck_in_the_status_pipe() {
    let mut rig = Rig::recording();
    rig.trigger();
    let (_reader, stdout) = full_pipe();
    let child = rig
        .stalled_command(start("", &rig.session), "wait for release")
        .stdout(stdout)
        .stderr(File::create(rig.session.directory.path().join("stderr")).unwrap())
        .spawn()
        .unwrap();
    wait_for(&rig.session, "writer-start");
    signal(&child, Signal::INT);
    wait_for(&rig.session, "publication-monitor");
    let child = rig.give_up(child);

    // One monitor can precede processing the second press. Wait for another
    // before allowing the writer to finish, with stdout still blocked.
    let log = rig.session.run_directory().join("runtime.jsonl");
    let monitors = fs::read_to_string(log)
        .unwrap()
        .matches("publication-monitor")
        .count();
    wait_for_all(&rig.session, "publication-monitor", monitors + 2);
    fs::write(rig.session.directory.path().join("waiting"), "").unwrap();
    assert!(end_of(child).success(), "{}", rig.output("stderr"));
    check_images(one(&rig.log(), "writer-complete")["path"].as_str().unwrap());
}

#[test]
fn confirmed_ctrl_c_ends_a_blocked_publication_and_names_the_recording() {
    let mut rig = Rig::recording();
    rig.trigger();
    let child = rig.stall(start("", &rig.session), "publish");
    signal(&child, Signal::INT);
    wait_for(&rig.session, "publication-monitor");
    assert!(rig.board().is_safe());
    let last = rig.finish(rig.give_up(child), 1);
    assert!(
        last["message"]
            .as_str()
            .unwrap()
            .contains("operator ended the wait")
    );
    assert_eq!(last["code"], "publication_failed");
    assert_eq!(last["summary"]["publication_failures"], 1);
    let name = "clip-0001.incomplete.h5";
    assert!(last["message"].as_str().unwrap().contains(name), "{last}");
    assert!(rig.output("stderr").contains(name));
    let log = rig.log();
    assert_eq!(log.last().unwrap()["event"], "shutdown-complete");
    assert_eq!(log.last().unwrap()["outstanding_segments"], 1);
    assert!(one(&log, "failure").to_string().contains(name));
    assert_ne!(rig.inspect_with_code(1)["outcome"], "complete");
}

#[test]
fn ctrl_c_ends_a_blocked_reservation_without_an_acknowledgement() {
    let mut rig = Rig::recording();
    rig.trigger();
    let child = rig.stall(start("", &rig.session), "run-directory");
    wait_for(&rig.session, "request");
    signal(&child, Signal::INT);
    rig.finish(child, 1);
    assert!(!rig.board().has_begun(Step::RaiseAcknowledgement));
    assert_ne!(one(&rig.log(), "request")["decision"], "accepted");
}

#[test]
fn reserving_images_during_discovery_cannot_configure_cameras_on_cancel() {
    let mut rig = Rig::recording();
    rig.script.faults.push(PlannedFault::new(
        Step::Discover,
        Fault::Slow(Duration::from_secs(1)),
    ));
    let child = rig.stall(start("", &rig.session), "image-pool");
    rig.wait_on_board(|board| board.has_begun(Step::Discover));
    signal(&child, Signal::INT);
    rig.finish(child, 130);
    assert!(rig.board().closed && !rig.board().has_begun(Step::Open));
    assert!(rig.output("stderr").contains("Ending the hardware search"));
}

#[test]
fn ctrl_c_ends_a_blocked_disk_or_allocation_during_startup() {
    for step in ["check-output", "create run", "image-pool", "save settings"] {
        let rig = Rig::recording();
        let child = rig.stall(start("", &rig.session), step);
        signal(&child, Signal::INT);
        rig.finish(child, 130);
        assert!(!rig.board().has_begun(Step::StartTriggers));
    }
}

impl Rig {
    fn keyboard(&self, terminal: &File, ignored: &str) -> Command {
        self.session
            .change("keyboard_enabled = false", "keyboard_enabled = true");
        let mut command = with_signals(ignored);
        command
            .args([
                "setsid",
                "--ctty",
                PROGRAM,
                "record",
                "--json",
                "--config",
                &self.session.config,
            ])
            .stdin(terminal.try_clone().unwrap());
        self.configure(&mut command);
        command
    }
}

#[test]
fn ctrl_c_ends_a_blocked_keyboard_open_after_the_cameras_opened() {
    let rig = Rig::recording();
    let (_screen, terminal) = terminal::terminal(80);
    let child = rig.stall(rig.keyboard(&terminal, ""), "open-keyboard");
    signal(&child, Signal::INT);
    rig.finish(child, 130);
    assert!(rig.board().has_begun(Step::Open));
    assert!(!rig.board().has_begun(Step::StartTriggers));
}

fn press(screen: &mut File) {
    // Press and release Ctrl+R.
    screen.write_all(b"\x1b[114;5u\x1b[114;1:3u").unwrap();
}

impl Recorder {
    fn answer_keyboard_queries(&mut self, screen: &mut File) -> io::Result<()> {
        // We keep the program side open to check its settings after exit, so
        // the screen cannot tell us when the recorder has gone away.
        let flags = fcntl_getfl(&*screen)?;
        fcntl_setfl(&*screen, flags | OFlags::NONBLOCK)?;
        let deadline = Instant::now() + Duration::from_secs(30);
        let interval = Duration::from_millis(20).try_into().unwrap();
        // The parent terminal already requested the extended keyboard protocol.
        let mut shown = b"\x1b[=7u".to_vec();
        let mut buffer = [0; 4096];
        for query in 1..=2 {
            loop {
                if let Some(status) = self.child().try_wait()? {
                    return Err(io::Error::other(format!(
                        "recorder exited before keyboard query {query} ({status})"
                    )));
                }
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("timed out waiting for keyboard query {query}"),
                    ));
                }
                let mut waiting = [PollFd::new(screen, PollFlags::IN)];
                match poll(&mut waiting, Some(&interval)) {
                    Ok(0) | Err(Errno::INTR) => continue,
                    result => result?,
                };
                match rustix::io::read(&*screen, &mut buffer) {
                    Err(Errno::AGAIN | Errno::INTR) => continue,
                    Ok(0) => return Err(io::Error::other("terminal closed during keyboard setup")),
                    result => shown.extend(&buffer[..result?]),
                }
                if shown.len() > 64 * 1024 {
                    return Err(io::Error::other("unexpected output during keyboard setup"));
                }
                if terminal::answer(screen, &shown) {
                    break;
                }
            }
        }
        fcntl_setfl(screen, flags)?;
        Ok(())
    }
}

#[test]
fn keyboard_setup_detects_a_silent_recorder_exit() {
    let (mut screen, terminal) = terminal::terminal(80);
    let child = Command::new("false")
        .stdin(terminal.try_clone().unwrap())
        .spawn()
        .unwrap();
    let mut recorder = Recorder(Some(child));
    let error = recorder.answer_keyboard_queries(&mut screen).unwrap_err();
    assert!(
        error.to_string().contains("exited before keyboard query 1"),
        "{error}"
    );
    assert_eq!(
        recorder.child().try_wait().unwrap().unwrap().code(),
        Some(1)
    );
}

impl Rig {
    fn armed_keyboard(&self, stall: Option<&str>) -> (File, File, Child, String) {
        let (screen, terminal, recorder, before) = self.guarded_keyboard(stall);
        (screen, terminal, recorder.into_child(), before)
    }

    fn guarded_keyboard(&self, stall: Option<&str>) -> (File, File, Recorder, String) {
        self.armed_with_signals(stall, "")
    }

    fn armed_with_signals(
        &self,
        stall: Option<&str>,
        ignored: &str,
    ) -> (File, File, Recorder, String) {
        let (mut screen, terminal) = terminal::terminal(80);
        let before = format!("{:?}", tcgetattr(&terminal).unwrap());
        let command = self.keyboard(&terminal, ignored);
        let mut recorder = Recorder(Some(match stall {
            Some(what) => self.with_stall(command, what),
            None => self.spawn(command),
        }));
        recorder
            .answer_keyboard_queries(&mut screen)
            .unwrap_or_else(|error| {
                panic!(
                    "{error}\n{}\n{}",
                    self.output("stderr"),
                    self.output("stdout")
                )
            });
        wait_for(&self.session, "trigger-eligibility");
        assert_ne!(format!("{:?}", tcgetattr(&terminal).unwrap()), before);
        (screen, terminal, recorder, before)
    }
}

#[test]
fn ignored_hangup_logs_the_end_of_keyboard_input_once_during_capture_or_saving() {
    for saving in [false, true] {
        let rig = Rig::recording();
        let (mut screen, _terminal, mut recorder, _) =
            rig.armed_with_signals(Some("wait for release"), "HUP");
        press(&mut screen);
        rig.wait_for_message("writer-start", recorder.child());
        if saving {
            signal(recorder.child(), Signal::TERM);
            rig.wait_for_message("Saving 1 recording", recorder.child());
        }
        drop(screen);
        let message = "Keyboard input ended";
        rig.wait_for_message(message, recorder.child());
        if !saving {
            signal(recorder.child(), Signal::TERM);
        }
        fs::write(rig.session.directory.path().join("waiting"), "").unwrap();
        let last = rig.finish(recorder.into_child(), 0);
        check_images(last["artifact_paths"][0].as_str().unwrap());
        let log = rig.log();
        assert_eq!(one(&log, "shutdown-requested")["reason"], "sigterm");
        let notices = log.iter().filter(|event| {
            event["event"] == "notice" && event["message"].as_str().unwrap().contains(message)
        });
        assert_eq!(notices.count(), 1);
    }
}

#[test]
fn keyboard_ctrl_c_works_until_the_writer_wait_ends() {
    let rig = Rig::recording();
    let (mut screen, terminal, mut child, before) = rig.armed_keyboard(Some("publish"));
    let ctrl_c = |screen: &mut File| screen.write_all(b"\x1b[99;5u\x1b[99;1:3u").unwrap();
    press(&mut screen);
    wait_for(&rig.session, "writer-start");
    ctrl_c(&mut screen);
    wait_for(&rig.session, "publication-monitor");
    ctrl_c(&mut screen);
    rig.wait_for_message("Ctrl+C again", &mut child);
    thread::sleep(Duration::from_secs(1));
    ctrl_c(&mut screen);
    let last = rig.finish(child, 1);
    assert_eq!(last["code"], "publication_failed");
    assert!(rig.output("stderr").contains("clip-0001.incomplete.h5"));
    assert_eq!(format!("{:?}", tcgetattr(&terminal).unwrap()), before);
}

#[test]
fn signals_and_terminal_close_finish_the_last_recording_with_their_own_reason() {
    for (stop, reason) in [
        (Some(Signal::INT), "ctrl-c"),
        (Some(Signal::TERM), "sigterm"),
        (Some(Signal::HUP), "sighup"),
        (None, "terminal-closed"),
    ] {
        let rig = live::configured("port = 0");
        let (mut screen, terminal, child, before) = rig.armed_keyboard(None);
        let mut page = live::watch(&rig);
        press(&mut screen);
        wait_for(&rig.session, "request");
        match stop {
            Some(stop) => signal(&child, stop),
            None => drop(screen),
        }
        while page.state["is_over"] != true {
            page.ask();
        }
        let title = match stop {
            Some(Signal::INT) => "Stopped by operator",
            None => "Terminal closed",
            _ => "Session stopped",
        };
        assert_eq!(page.state["outcome"]["title"], title);
        let last = rig.finish(child, 0);
        if stop.is_some() {
            assert_eq!(format!("{:?}", tcgetattr(&terminal).unwrap()), before);
        }
        check_images(last["artifact_paths"][0].as_str().unwrap());
        let log = rig.log();
        assert_eq!(one(&log, "shutdown-requested")["reason"], reason);
        let position = |name| log.iter().position(|event| event["event"] == name).unwrap();
        assert!(position("shutdown-requested") < position("capture-complete"));
        assert!(rig.board().closed);
    }
}

#[test]
fn capacity_refuses_until_release_and_only_committed_requests_raise_the_output() {
    let rig = Rig::recording();
    let (mut screen, _terminal, child, _) = rig.armed_keyboard(Some("wait for release"));
    press(&mut screen);
    wait_for(&rig.session, "writer-start");
    press(&mut screen);
    wait_for_all(&rig.session, "request", 2);
    fs::write(rig.session.directory.path().join("waiting"), "").unwrap();
    wait_for(&rig.session, "capacity-released");
    press(&mut screen);
    wait_for_all(&rig.session, "request", 3);
    signal(&child, Signal::INT);
    let last = rig.finish(child, 0);
    let log = rig.log();
    let entries = |name: &'static str| log.iter().filter(move |event| event["event"] == name);
    let requests: Vec<_> = entries("request").collect();
    let decisions: Vec<_> = requests
        .iter()
        .map(|request| &request["decision"])
        .collect();
    assert_eq!(decisions, ["accepted", "writer_busy", "accepted"]);
    assert!(requests[1]["boundary_committed_ns"].is_null());
    let pulses: Vec<_> = entries("acknowledgement")
        .filter(|event| event["phase"] == "command-issued")
        .collect();
    assert_eq!(pulses.len(), 2);
    for (pulse, request) in pulses.iter().zip([requests[0], requests[2]]) {
        assert_eq!(pulse["event_id"], request["event_id"]);
        assert!(
            pulse["high_started_ns"].as_u64().unwrap()
                >= request["boundary_committed_ns"].as_u64().unwrap()
        );
        check_images(request["event_id"].as_str().unwrap());
    }
    let board = rig.board();
    let raised = board
        .log
        .iter()
        .filter(|line| *line == "begin RaiseAcknowledgement");
    assert_eq!(raised.count(), 2, "{board:?}");
    assert_eq!(last["summary"]["saved_valid"], 2);
    assert_eq!(last["summary"]["rejected"], 1);
}

#[test]
fn a_writer_failure_only_costs_its_recording_and_changes_the_exit_code() {
    let rig = Rig::recording();
    let (mut screen, _terminal, child, _) = rig.armed_keyboard(Some("second recording"));
    press(&mut screen);
    wait_for(&rig.session, "capacity-released");
    press(&mut screen);
    let last = rig.finish(child, 1);
    assert_eq!(last["code"], "publication_failed");
    assert_eq!(last["summary"]["saved_valid"], 1);
    assert_eq!(last["summary"]["publication_failures"], 1);
    let log = rig.log();
    check_images(one(&log, "writer-complete")["path"].as_str().unwrap());
    assert!(
        one(&log, "writer-failure")["event_id"]
            .as_str()
            .unwrap()
            .ends_with("clip-0002.h5")
    );
    assert_eq!(log.last().unwrap()["summary"], last["summary"]);
}

impl Rig {
    fn wait_on_board(&self, condition: impl Fn(&Board) -> bool) {
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            let board = self.board();
            if condition(&board) {
                return;
            }
            assert!(
                Instant::now() < until,
                "{board:?} {}",
                self.output("stderr")
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
}

#[test]
fn ctrl_c_during_search_open_start_and_history_stops_before_admission() {
    for step in [
        Step::Discover,
        Step::Open,
        Step::StartAcquisition,
        Step::StartTriggers,
        Step::TakeImage {
            camera: CameraName::ALL[0],
            pulse: 3,
        },
    ] {
        let mut rig = Rig::recording();
        rig.session.change("frames = 4\n", "frames = 100\n");
        let slow = Fault::Slow(Duration::from_millis(
            if matches!(step, Step::TakeImage { .. }) {
                10
            } else {
                500
            },
        ));
        rig.script.faults.push(PlannedFault::new(step, slow));
        let child = rig.start();
        rig.wait_on_board(|board| board.has_begun(step));
        signal(&child, Signal::INT);
        let last = rig.finish(child, 130);
        assert_eq!(last["code"], "interrupted", "{step:?}");
        if matches!(step, Step::Discover | Step::Open | Step::StartAcquisition) {
            assert!(!rig.board().has_begun(Step::StartTriggers), "{step:?}");
        }
        assert!(!rig.board().has_begun(Step::RaiseAcknowledgement));
    }
}

#[test]
fn replacing_the_log_or_settings_fails_the_run_and_preserves_the_recording() {
    for name in ["runtime.jsonl", "effective-session.toml"] {
        let mut rig = live::configured("port = 0");
        rig.trigger();
        let child = rig.start();
        let mut page = live::watch(&rig);
        wait_for(&rig.session, "writer-complete");
        let run = rig.session.run_directory();
        let original = run.join("rotated");
        fs::rename(run.join(name), &original).unwrap();
        fs::write(run.join(name), "another program").unwrap();
        signal(&child, Signal::INT);
        while page.state["is_over"] != true {
            page.ask();
        }
        let outcome = &page.state["outcome"];
        assert_eq!(outcome["is_failure"], true, "{outcome}");
        assert_eq!(outcome["saved_valid"], 1);
        assert!(
            outcome["cause"].as_str().unwrap().contains(name),
            "{outcome}"
        );
        let last = rig.finish(child, 1);
        assert_eq!(last["event"], "error");
        assert_eq!(last["summary"]["saved_valid"], 1);
        assert!(last["message"].as_str().unwrap().contains(name), "{last}");
        assert!(rig.output("stderr").contains(name));
        assert_eq!(fs::read(run.join(name)).unwrap(), b"another program");
        if name == "runtime.jsonl" {
            let rotated = lines(&fs::read(original).unwrap());
            assert_eq!(rotated.last().unwrap()["event"], "shutdown-complete");
        } else {
            assert!(original.is_file());
        }
        check_images(run.join("clip-0001.h5").to_str().unwrap());
    }
}

#[test]
fn a_moved_run_fails_and_reports_the_new_location() {
    let mut rig = Rig::recording();
    rig.trigger();
    let child = rig.start();
    wait_for(&rig.session, "writer-complete");
    let moved = rig.session.directory.path().join("moved");
    fs::rename(rig.session.run_directory(), &moved).unwrap();
    signal(&child, Signal::INT);
    let last = rig.finish(child, 1);
    let path = moved.to_str().unwrap();
    assert!(last["message"].as_str().unwrap().contains(path), "{last}");
    assert!(rig.output("stderr").contains(path));
    check_images(moved.join("clip-0001.h5").to_str().unwrap());
}

#[test]
fn killing_the_recorder_stops_both_outputs_and_leaves_no_false_success() {
    let mut rig = Rig::recording();
    rig.trigger();
    let mut child = rig.start();
    wait_for(&rig.session, "writer-complete");
    child.kill().unwrap();
    child.wait().unwrap();
    rig.wait_on_board(|board| board.closed && board.is_safe());
    let log = rig.log();
    assert!(
        !log.iter()
            .any(|entry| entry["event"] == "shutdown-complete")
    );
    check_images(one(&log, "writer-complete")["path"].as_str().unwrap());
    assert_eq!(rig.inspect()["outcome"], "unknown");
}

#[test]
fn killing_the_camera_process_finishes_with_a_fault_and_a_cleanup() {
    let mut rig = Rig::recording();
    rig.without_recovery();
    // Give the recorder time to arm. At 25 Hz the input rises near pulse 37.
    // Block roughly halfway through the 32 post-trigger frames so that
    // scheduling delays can move the boundary without losing the window.
    rig.session
        .change("frame_rate_hz = 125", "frame_rate_hz = 25");
    rig.script.front_input = vec![(Duration::from_millis(1500), true)];
    let blocked = Step::TakeImage {
        camera: CameraName::ALL[0],
        pulse: 52,
    };
    rig.script
        .faults
        .push(PlannedFault::new(blocked, Fault::Hang));
    let mut child = rig.start();
    rig.wait_on_board(|board| board.has_begun(blocked));
    // The acquisition error is primary only once the acknowledgement is
    // complete. A request alone can still be waiting for either edge.
    rig.wait_for_log(
        &mut child,
        "\"event\":\"acknowledgement\"",
        2,
        Duration::from_secs(5),
    );
    let camera = lifetime::watch(&child, CAMERAS).expect("camera process");
    rustix::process::pidfd_send_signal(&camera, Signal::KILL).unwrap();
    let last = rig.finish(child, 1);
    assert_eq!(last["code"], "acquisition_failed");
    assert_eq!(last["summary"]["accepted"], 1);
    assert_eq!(last["summary"]["incomplete"], 1);
    assert_eq!(last["summary"]["saved_valid"], 0);
    assert!(rig.board().has_begun(Step::CleanUp));
    let log = rig.log();
    assert_eq!(one(&log, "failure")["error_type"], "acquisition");
    assert!(log.iter().any(|e| e["event"] == "acknowledgement"
        && e["phase"] == "completed"
        && e["failure"].is_null()));
    assert_eq!(log.last().unwrap()["acknowledgement_output"], "low");

    let cut = one(&log, "segment-incomplete");
    assert_eq!(cut["event_id"], one(&log, "request")["event_id"]);
    let path = cut["path"].as_str().unwrap();
    assert!(path.ends_with("/clip-0001.incomplete.h5"));
    assert!(!rig.session.run_directory().join("clip-0001.h5").exists());
    let file = check_window(path, 0, Some(&cut["frame_counts"]));
    let contents = file.contents();
    assert_eq!(
        contents.completion_state(),
        Some(CompletionState::Incomplete)
    );

    // check_window checks the pixels and consecutive IDs. Anchor both ends
    // to the trigger and the last group actually received by the recorder.
    let pre = one(&log, "startup")["pre_trigger_frames"].as_u64().unwrap() as usize;
    let trigger = contents.trigger.as_ref().unwrap();
    let names = trigger.boundary_cameras.as_ref().unwrap();
    let boundaries = trigger.boundary_frame_ids.as_ref().unwrap();
    let stopped = one(&log, "acquisition-stopped");
    for id in ["synthetic-1", "synthetic-2"] {
        let camera = contents
            .cameras
            .iter()
            .find(|camera| camera.hardware_id.as_deref() == Some(id))
            .unwrap();
        let index = names.iter().position(|name| name == id).unwrap();
        let frames = camera.frame_ids.as_ref().unwrap();
        assert_eq!(
            frames.len() as u64,
            camera.stored_images.as_ref().unwrap().count
        );
        assert!(frames.len() > pre, "no post-trigger image for {id}");
        assert_eq!(frames[pre - 1], boundaries[index]);
        assert_eq!(stopped["frame_ids"][id], *frames.last().unwrap());
    }
    assert_eq!(one(&log, "shutdown-complete")["summary"], last["summary"]);
    let report = rig.inspect();
    assert_eq!(report["outcome"], "explained", "{report}");
    assert_eq!(report["summary"]["request_states"]["incomplete"], 1);
}

#[test]
fn a_crash_before_acknowledgement_low_preserves_the_hardware_failure() {
    let mut rig = Rig::recording();
    rig.without_recovery();
    rig.trigger();
    rig.script
        .faults
        .push(PlannedFault::new(Step::LowerAcknowledgement, Fault::Crash));
    let last = rig.finish(rig.start(), 3);
    assert_eq!(last["code"], "hardware_unavailable");
    assert_eq!(last["summary"]["accepted"], 1);
    assert_eq!(last["summary"]["saved_valid"], 0);
    assert!(rig.board().has_begun(Step::CleanUp));
    let log = rig.log();
    assert!(log.iter().any(|e| e["event"] == "acknowledgement"
        && e["phase"] == "low-failed"
        && e["failure"].is_string()));
    // Cleanup can confirm safety without proving the original pulse.
    let stopped = one(&log, "shutdown-complete");
    assert_eq!(stopped["acknowledgement_output"], "low");
    assert_eq!(stopped["frame_triggers_stopped"], true);
}

#[test]
fn unsafe_outputs_are_reported_before_waiting_for_a_stalled_writer() {
    let mut rig = Rig::recording();
    rig.trigger();
    rig.script.faults = vec![
        PlannedFault::new(Step::Close, Fault::Crash),
        PlannedFault::new(Step::CleanUp, Fault::Fail("cleanup failed".into())),
    ];
    let (reader, stdout) = full_pipe();
    let mut child = rig
        .stalled_command(start("", &rig.session), "publish")
        .stdout(stdout)
        .stderr(File::create(rig.session.directory.path().join("stderr")).unwrap())
        .spawn()
        .unwrap();
    wait_for(&rig.session, "writer-start");
    signal(&child, Signal::INT);
    wait_for(&rig.session, "publication-monitor");
    let before = rig.log();
    let early = rig.output("stderr");
    signal(&child, Signal::INT);
    rig.wait_for_message("Ctrl+C again", &mut child);
    // The warning had to reach stderr even while stdout was blocked. Now
    // let the confirmation prompt through before pressing Ctrl+C again.
    let (shown, prompt) = std::sync::mpsc::channel();
    let drain = thread::spawn(move || {
        use io::BufRead;
        for line in io::BufReader::new(reader).lines() {
            if line.unwrap().contains("Ctrl+C again") {
                shown.send(()).unwrap();
            }
        }
    });
    prompt.recv_timeout(Duration::from_secs(5)).unwrap();
    thread::sleep(Duration::from_secs(1));
    signal(&child, Signal::INT);
    assert_eq!(end_of(child).code(), Some(3));
    drain.join().unwrap();
    let errors = rig.output("stderr");
    assert!(errors.contains("clip-0001"));
    assert!(errors.contains(". Unfinished recording:"), "{errors}");
    assert!(early.contains("may still be on"), "{early}");
    assert!(errors[early.len()..].contains("outputs"), "{errors}");
    assert!(
        before
            .iter()
            .any(|entry| entry.to_string().contains("may still be on"))
    );
}

#[test]
fn a_failed_final_cleanup_names_the_outputs_that_may_be_on() {
    let mut rig = Rig::recording();
    rig.script.faults = vec![
        PlannedFault::new(Step::Close, Fault::Crash),
        PlannedFault::new(Step::CleanUp, Fault::Fail("cleanup failed".into())),
    ];
    let child = rig.start();
    wait_for(&rig.session, "trigger-eligibility");
    signal(&child, Signal::INT);
    let last = rig.finish(child, 3);
    assert!(
        last["message"].as_str().unwrap().contains("outputs"),
        "{last}"
    );
    assert!(rig.output("stderr").contains("outputs"));
    assert!(!rig.output("stderr").contains("initialization failed"));
    assert_eq!(
        rig.log().last().unwrap()["acknowledgement_output"],
        "unknown"
    );
}

#[test]
fn text_reports_arming_the_saved_path_and_totals() {
    let mut rig = live::configured("port = 0");
    // At 20 Hz the simulated buffers cover half a second of scheduling delays.
    // Give the recorder time to fill its history before the rising edge.
    rig.session
        .change("frame_rate_hz = 125", "frame_rate_hz = 20");
    rig.script.front_input = vec![(Duration::from_secs(1), true)];
    let mut command = Command::new(PROGRAM);
    command.args(["record", "--config", &rig.session.config, "--color=never"]);
    rig.configure(&mut command);
    let mut child = Recorder(Some(rig.spawn(command)));
    wait_for(&rig.session, "request");
    signal(child.child(), Signal::INT);
    let status = end_of(child.into_child());
    let log = rig.log();
    let lost = || {
        let stop = log
            .iter()
            .rev()
            .find(|line| line["event"] == "acquisition-stopped");
        ["synthetic-1", "synthetic-2"].map(|camera| {
            stop.and_then(|line| {
                line["transport_counters"][camera]["camera_frame_lost_count"].as_u64()
            })
        })
    };
    assert!(
        status.success(),
        "{status}, frames lost per camera {:?}\n{}",
        lost(),
        rig.output("stderr")
    );
    let board = rig.board();
    assert!(
        board.closed && board.is_safe(),
        "board still open or outputs unsafe, frames lost per camera {:?}\n{}",
        lost(),
        rig.output("stderr")
    );
    let shown = rig.output("stdout");
    check_images(one(&log, "writer-complete")["path"].as_str().unwrap());
    let ready = one(&log, "preview-ready");
    for field in ["url", "ssh_forwarding"] {
        assert_eq!(shown.matches(ready[field].as_str().unwrap()).count(), 1);
    }
    for expected in [
        "Recording session",
        "Ready for a Recording Trigger",
        "clip-0001.h5",
        "Session stopped  1 accepted",
    ] {
        assert!(shown.contains(expected), "{shown}");
    }
}

#[test]
fn a_failed_camera_close_is_reported_even_with_both_outputs_low() {
    let mut rig = Rig::recording();
    rig.script.faults.push(PlannedFault::new(
        Step::Close,
        Fault::Fail("cannot release camera".into()),
    ));
    let child = rig.start();
    wait_for(&rig.session, "trigger-eligibility");
    signal(&child, Signal::INT);
    let last = rig.finish(child, 3);
    assert_eq!(last["code"], "hardware_unavailable");
    let log = rig.log();
    let failure = one(&log, "cleanup-failure");
    assert_eq!(failure["stage"], "recording-hardware-close");
    assert!(
        failure["message"]
            .as_str()
            .unwrap()
            .contains("cannot release camera")
    );
    assert!(rig.output("stderr").contains("cannot release camera"));
}

#[test]
fn a_rate_refusal_preserves_the_error_and_offers_a_measured_group_rate() {
    let mut rig = Rig::recording();
    rig.script.acquisition_limit_hz = Some((CameraName::Camera1, 100.0));
    let last = rig.finish(rig.start(), 3);
    let message = last["message"].as_str().unwrap();
    assert!(
        message.contains("camera1 cannot deliver 125 Hz"),
        "{message}"
    );
    // A rate of 100 Hz needs the 0.5 percent camera margin.
    assert!(
        message.contains("Try 99.5 Hz for the whole group"),
        "{message}"
    );
    assert!(!rig.board().has_begun(Step::StartTriggers));
    assert!(!rig.board().has_begun(Step::CleanUp));
    let log = rig.log();
    assert!(!log.iter().any(|event| event["event"] == "startup"));
    assert_eq!(log.last().unwrap()["event"], "shutdown-complete");
}

#[test]
fn the_suggested_rate_uses_the_range_of_the_generator_by_serial() {
    let mut rig = Rig::recording();
    let mut found = inventory();
    let first = found.cameras[0].state.as_mut().unwrap();
    let rate = first.ranges.frame_rate_hz.as_mut().unwrap();
    rate.lowest = 1.0;
    rate.step = Some(1.0);
    // The generator is the first serial, here the last in discovery order.
    found.cameras.reverse();
    rig.script.inventory = Some(found);
    rig.script.acquisition_limit_hz = Some((CameraName::Camera2, 100.0));
    let last = rig.finish(rig.start(), 3);
    let message = last["message"].as_str().unwrap();
    assert!(
        message.contains("Try 99 Hz for the whole group"),
        "{message}"
    );
    assert!(!rig.board().has_begun(Step::StartTriggers));
}

#[test]
fn a_rejected_readback_closes_the_cameras_and_keeps_the_reason() {
    let mut rig = Rig::recording();
    rig.script.different_settings.push(DifferentSetting {
        camera: CameraName::ALL[0],
        setting: Setting::Gain,
        value: 4.0,
    });
    let last = rig.finish(rig.start(), 3);
    assert!(last["message"].as_str().unwrap().contains("Gain"), "{last}");
    assert!(!rig.board().has_begun(Step::StartTriggers));
    let log = rig.log();
    assert!(
        one(&log, "failure")["message"]
            .as_str()
            .unwrap()
            .contains("Gain")
    );
    assert_eq!(log.last().unwrap()["event"], "shutdown-complete");
    assert!(
        !rig.board().has_begun(Step::CleanUp),
        "the process can close normally"
    );
}

#[test]
fn an_unresponsive_keyboard_fails_before_pulses_and_closes_the_cameras() {
    let rig = Rig::recording();
    let (_screen, terminal) = terminal::terminal(80);
    let before = format!("{:?}", tcgetattr(&terminal).unwrap());
    let last = rig.finish(rig.spawn(rig.keyboard(&terminal, "")), 2);
    assert_eq!(last["code"], "invalid_configuration");
    assert_eq!(format!("{:?}", tcgetattr(&terminal).unwrap()), before);
    let log = rig.log();
    assert_eq!(one(&log, "failure")["error_type"], "configuration");
    assert_eq!(
        one(&log, "acquisition-stopped")["frame_triggers_stopped"],
        true
    );
    assert!(rig.board().closed && !rig.board().has_begun(Step::StartTriggers));
}

#[test]
fn ctrl_c_during_a_failed_search_keeps_the_failure_after_cleanup() {
    let mut rig = Rig::recording();
    rig.script.faults.extend([
        PlannedFault::new(Step::Discover, Fault::Slow(Duration::from_millis(500))),
        PlannedFault::new(Step::Discover, Fault::Crash),
    ]);
    let child = rig.start();
    rig.wait_on_board(|board| board.has_begun(Step::Discover));
    signal(&child, Signal::INT);
    // The operator should see progress while the search is still running.
    rig.wait_on_board(|board| {
        board.has_begun(Step::CleanUp)
            || rig.output("stderr").contains("Ending the hardware search")
    });
    let before_cleanup = !rig.board().has_begun(Step::CleanUp);
    let last = rig.finish(child, 3);
    assert!(before_cleanup, "{}", rig.output("stderr"));
    assert_eq!(last["code"], "discovery_failed", "{last}");
    assert!(
        last["message"].as_str().unwrap().contains("signal 6"),
        "{last}"
    );
    assert!(rig.board().has_begun(Step::CleanUp));
    assert!(!rig.board().has_begun(Step::Open));
}

#[test]
fn an_interrupted_open_logs_the_cleanup_even_when_it_failed() {
    for fail in [true, false] {
        let mut rig = Rig::recording();
        rig.script
            .faults
            .push(PlannedFault::new(Step::Open, Fault::Hang));
        if fail {
            rig.script.faults.push(PlannedFault::new(
                Step::CleanUp,
                Fault::Fail("cleanup failed".into()),
            ));
        }
        let child = rig.start();
        rig.wait_on_board(|board| board.has_begun(Step::Open));
        signal(&child, Signal::INT);
        let (exit, code, error_type) = if fail {
            (3, "hardware_unavailable", "hardware")
        } else {
            (130, "interrupted", "interrupted")
        };
        assert_eq!(end_of(child).code(), Some(exit));
        let shown = lines(rig.output("stdout").as_bytes());
        let last = shown.last().unwrap();
        assert_eq!(last["code"], code, "{last}");
        let log = rig.log();
        let failure = one(&log, "failure");
        assert_eq!(failure["error_type"], error_type);
        let report = rig.inspect();
        assert_eq!(report["outcome"], "explained", "{report}");
        let warnings = report["warnings"].to_string();
        assert!(
            warnings.contains("interrupted before startup completed"),
            "{warnings}"
        );
        assert!(!warnings.contains("never opened"), "{warnings}");
        let end = one(&log, "shutdown-complete");
        if fail {
            assert!(
                last["message"].as_str().unwrap().contains("cleanup failed"),
                "{last}"
            );
            assert_eq!(end["acknowledgement_output"], "unknown");
            assert!(end["frame_triggers_stopped"].is_null());
            assert!(
                one(&log, "cleanup-failure")
                    .to_string()
                    .contains("cleanup failed")
            );
            assert!(warnings.contains("cleanup failed"), "{warnings}");
            assert!(warnings.contains("does not know whether"), "{warnings}");
        } else {
            assert_eq!(end["acknowledgement_output"], "low");
            assert_eq!(end["frame_triggers_stopped"], true);
        }
    }
}

#[test]
fn a_crash_while_opening_logs_the_state_after_cleanup() {
    let mut rig = Rig::recording();
    rig.script
        .faults
        .push(PlannedFault::new(Step::Open, Fault::Crash));
    rig.finish(rig.start(), 3);
    let board = rig.board();
    assert!(
        board.has_begun(Step::Discover) && board.has_begun(Step::Open),
        "{}",
        rig.diagnostics(&board)
    );
    let log = rig.log();
    assert_eq!(
        one(&log, "shutdown-complete")["acknowledgement_output"],
        "low"
    );
    assert_ne!(rig.inspect()["outcome"], "complete");
}

#[test]
fn the_camera_program_only_explains_the_step_that_failed() {
    for fail in [false, true] {
        let mut rig = Rig::recording();
        rig.script.faults = vec![
            PlannedFault::new(Step::Discover, Fault::Print(50)),
            PlannedFault::new(Step::Open, Fault::Print(50)),
        ];
        if fail {
            rig.script
                .faults
                .push(PlannedFault::new(Step::Open, Fault::Crash));
        }
        let child = rig.start();
        if !fail {
            wait_for(&rig.session, "trigger-eligibility");
            signal(&child, Signal::INT);
        }
        rig.finish(child, if fail { 3 } else { 0 });
        let errors = rig.output("stderr");
        // Each process writes a line on stdout and one on stderr.
        assert_eq!(
            errors.matches("Camera program: vvv").count(),
            if fail { 2 } else { 0 },
            "{errors}"
        );
    }
}

#[test]
fn only_recent_camera_output_explains_a_failure_unless_verbose() {
    for verbose in [false, true] {
        let mut rig = Rig::recording();
        rig.script.faults = vec![
            PlannedFault::new(Step::Open, Fault::Print(50)),
            PlannedFault::new(Step::Open, Fault::Slow(Duration::from_secs(3))),
            PlannedFault::new(Step::Open, Fault::Print(200)),
            PlannedFault::new(Step::Open, Fault::Crash),
        ];
        let mut arguments = vec!["record", "--config", &rig.session.config];
        if verbose {
            arguments.push("--verbose");
        }
        let (code, shown, errors) = rig.run(&arguments);
        assert_eq!(code, 3, "{shown}\n{errors}");
        // One old and two recent lines on each of stdout and stderr.
        let printed = "Camera program: vvv";
        assert_eq!(
            errors.matches(printed).count(),
            if verbose { 6 } else { 4 },
            "{errors}"
        );
        assert!(!shown.contains("vvvv"));
        let log = rig.log();
        assert!(!log.iter().any(|entry| entry.to_string().contains("vvvv")));
        assert_eq!(
            one(&log, "shutdown-complete")["acknowledgement_output"],
            "low"
        );
    }
}

#[test]
fn the_exact_rate_after_opening_can_refuse_a_different_region() {
    let mut rig = Rig::recording();
    rig.session.change(
        "16, 32, 80, 60]",
        "0, 0, 80, 2048]\nexposure_time_us = 1500",
    );
    rig.session
        .change("frame_rate_hz = 125", "frame_rate_hz = 215");
    rig.script
        .faults
        .push(PlannedFault::new(Step::StartTriggers, Fault::Crash));
    let last = rig.finish(rig.start(), 3);
    assert!(rig.board().has_begun(Step::Open));
    assert!(!rig.board().has_begun(Step::StartTriggers));
    assert!(
        last["message"].as_str().unwrap().contains("212.61 Hz"),
        "{last}"
    );
}

#[test]
fn memory_lost_during_the_survey_prevents_camera_configuration() {
    let rig = Rig::recording();
    fs::write(
        rig.session.directory.path().join("waiting"),
        "MemAvailable: 8192 kB
",
    )
    .unwrap();
    let child = rig.with_stall(start("", &rig.session), "memory after survey");
    let last = rig.finish(child, 1);
    let reason = last["message"].as_str().unwrap();
    assert!(reason.contains("exceeds available memory"), "{reason}");
    assert!(rig.board().closed && !rig.board().has_begun(Step::Open));
    assert!(!rig.session.directory.path().join("recordings").exists());
}

#[test]
fn memory_and_disk_shortages_both_refuse_the_session_before_opening() {
    let rig = Rig::new();
    rig.session
        .change("recording_capacity = 1", "recording_capacity = 10000000");
    let last = rig.finish(rig.start(), 1);
    let reason = last["message"].as_str().unwrap();
    assert!(reason.contains("exceeds available memory"), "{reason}");
    assert!(reason.contains("exceeds free disk space"), "{reason}");
    assert!(!rig.board().has_begun(Step::Open));
    assert!(!rig.session.directory.path().join("recordings").exists());
}

impl Rig {
    fn limited(&self, limit: &str) -> Child {
        let mut command = Command::new("prlimit");
        command.args([
            limit,
            "--",
            PROGRAM,
            "record",
            "--json",
            "--config",
            &self.session.config,
        ]);
        self.configure(&mut command);
        self.spawn(command)
    }
}

#[test]
fn the_file_size_limit_refuses_the_recording_before_opening() {
    let rig = Rig::recording();
    refused_before_opening(&rig, "--fsize=65536", "record estimate exceeds the limit");
}

#[test]
fn the_file_size_limit_refuses_the_image_pool_before_opening() {
    let rig = Rig::recording();
    rig.session
        .change("recording_capacity = 1", "recording_capacity = 4");
    // One recording and even the unpadded images fit in 1.5 MiB.
    refused_before_opening(
        &rig,
        "--fsize=1572864",
        "shared image pool exceeds the limit",
    );
}

fn refused_before_opening(rig: &Rig, limit: &str, reason: &str) {
    let last = rig.finish(rig.limited(limit), 1);
    assert!(last["message"].as_str().unwrap().contains(reason), "{last}");
    assert!(!rig.board().has_begun(Step::Open));
    assert!(!rig.session.directory.path().join("recordings").exists());
}

#[test]
fn unlocked_memory_and_each_cameras_connector_channel_and_rate_reach_the_log() {
    let mut rig = Rig::recording();
    rig.session
        .change("[camera2]", "[camera2]\nroi = [0, 0, 80, 120]");
    rig.trigger();
    let child = rig.limited("--memlock=0");
    wait_for(&rig.session, "writer-complete");
    signal(&child, Signal::INT);
    rig.finish(child, 0);
    let log = rig.log();
    assert!(
        log.iter()
            .any(|e| e["event"] == "notice" && e.to_string().contains("ulimit -l"))
    );
    let hardware = one(&log, "hardware-configuration");
    for (id, connector, height) in [("synthetic-1", 1, 60), ("synthetic-2", 2, 120)] {
        let camera = &hardware["cameras"][id];
        assert_eq!(hardware["ports"][id], connector);
        assert_eq!(camera["channel"], connector - 1);
        let rate = camera["camera"]["maximum_acquisition_rate_hz"]
            .as_f64()
            .unwrap();
        let expected = 1e6 / cam_recorder_camera_simulation::readout_us(height);
        assert!(
            (rate - expected).abs() < 1e-9,
            "{id}: {rate} instead of {expected}"
        );
    }
}
