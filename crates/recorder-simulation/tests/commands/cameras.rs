//! `list`, `check` and `record` with the camera program of the recorder and simulated cameras.

mod recording;

use super::*;
use cam_recorder_camera_protocol::{
    CameraError, CameraState, FoundCamera, Inventory, PciLink, SettingRange,
};
use cam_recorder_camera_simulation::{Board, Fault, PlannedFault, Script, Step, inventory};

const CAMERAS: &str = env!("CARGO_BIN_EXE_cam-recorder-simulated-cameras");
const UNCHECKED: &str = "nothing has checked the outputs of the frame grabber";

/// A session for the simulated cameras, the file that stands for their board, and another one
/// that the recorder locks like the device file of a board.
struct Rig {
    session: Session,
    device: PathBuf,
    script: Script,
    program: String,
}

impl Rig {
    fn new() -> Self {
        let session = Session::new();
        session.change("board-7", "SN_Synthetic-Board");
        session.change("cam-left", "synthetic-1");
        session.change("cam-right", "synthetic-2");
        let board = session.directory.path().join("board");
        // As a killed process leaves it.
        fs::write(&board, "pulses on\nacknowledgement high\n").unwrap();
        let device = session.directory.path().join("device");
        fs::write(&device, "").unwrap();
        let script = Script {
            board: Some(board.to_str().unwrap().into()),
            ..Script::default()
        };
        Self {
            session,
            device,
            script,
            program: CAMERAS.into(),
        }
    }

    fn with(inventory: Inventory) -> Self {
        let mut rig = Self::new();
        rig.script.inventory = Some(inventory);
        rig
    }

    fn failing(step: Step, fault: Fault) -> Self {
        let mut rig = Self::new();
        rig.script.faults = vec![PlannedFault::new(step, fault)];
        rig
    }

    fn command(&self, arguments: &[&str]) -> Command {
        let mut command = command("", arguments);
        self.configure(&mut command);
        command
    }

    fn configure(&self, command: &mut Command) {
        command
            .env("SIMULATED_CAMERAS", CAMERAS)
            .env("CAMERA_PROGRAM", &self.program)
            .env("CAMERA_SCRIPT", self.script.clone().into_argument())
            .env("BOARD", &self.device);
    }

    fn run(&self, arguments: &[&str]) -> (i32, String, String) {
        let output = self.command(arguments).output().unwrap();
        let shown = |bytes: &[u8]| text(bytes).to_owned();
        let code = output.status.code().unwrap();
        (code, shown(&output.stdout), shown(&output.stderr))
    }

    fn json(&self, command: &str) -> (i32, Value) {
        let mut arguments = vec![command, "--json"];
        if command == "check" {
            arguments.extend(["--config", &self.session.config]);
        }
        let (code, output, _) = self.run(&arguments);
        (code, serde_json::from_str(&output).unwrap())
    }

    /// The exit code, the reasons against a recording and all comparisons that failed.
    fn check(&self) -> (i32, String, Vec<String>) {
        let (code, document) = self.json("check");
        let record = &document["operations"]["record"];
        assert_eq!(record["status"] == "ready", code == 0, "{document}");
        let reasons: Vec<_> = record["reasons"].as_array().unwrap().iter().collect();
        let failed = document["hardware_comparisons"].as_array().unwrap().iter();
        let failed = failed.filter(|comparison| comparison["passed"] == false);
        let names = failed.map(|comparison| comparison["name"].as_str().unwrap().to_owned());
        (code, json!(reasons).to_string(), names.collect())
    }

    fn check_text(&self) -> (i32, String, String) {
        self.run(&["check", "--config", &self.session.config])
    }

    fn board(&self) -> Board {
        Board::read(self.script.board.as_ref().unwrap().as_ref()).unwrap()
    }
}

/// The simulated cameras after a change of the first one.
fn changed(change: impl FnOnce(&mut FoundCamera)) -> Inventory {
    let mut inventory = inventory();
    change(&mut inventory.cameras[0]);
    inventory
}

fn changed_state(change: impl FnOnce(&mut CameraState)) -> Inventory {
    changed(|camera| change(camera.state.as_mut().unwrap()))
}

fn comparison<'a>(document: &'a Value, name: &str) -> &'a Value {
    let comparisons = document["hardware_comparisons"].as_array().unwrap();
    let mut comparisons = comparisons.iter();
    comparisons.find(|one| one["name"] == name).unwrap()
}

#[test]
fn a_search_shows_the_cameras_and_leaves_the_outputs_off() {
    let rig = Rig::new();
    let (code, shown, errors) = rig.run(&["list"]);
    assert_eq!((code, &*errors), (0, ""));
    let expected = "\
Detected frame grabbers
  Frame grabber  Serial           Model       Applet
  1              synthetic-board  iW-CXP12-Q  Acq_QuadCXP12Area

Detected cameras
  Camera    Serial       Model          Frame grabber  CXP port
  Camera 1  synthetic-1  a2A2448-210cm  1              1
  Camera 2  synthetic-2  a2A2448-210cm  1              2

Frame Trigger support in cam-recorder: internal generator only.
";
    assert_eq!(shown, expected);
    assert!(rig.board().is_safe());

    let (_, document) = rig.json("list");
    assert_eq!(document["error"], Value::Null);
    let camera = &document["cameras"][1];
    let facts = [
        ("board_interface_id", json!("iW-CXP12-Q SN_synthetic-board")),
        ("port", json!("1")),
        ("image_shape", json!([2048, 2448])),
        ("exposure_us", json!(1000.0)),
        ("device_id", json!("synthetic-2-Acq_QuadCXP12Area-1")),
    ];
    for (key, value) in facts {
        assert_eq!(camera[key], value, "{key}");
    }
    let capabilities = &camera["capabilities"];
    assert_eq!(capabilities["numeric"].as_object().unwrap().len(), 10);
    assert_eq!(capabilities["boolean"], json!(["reverse_x", "reverse_y"]));
}

#[test]
fn listing_identities_shows_only_the_board_and_camera_addresses() {
    let mut found = inventory();
    found.cameras[0].connector = 4;
    let rig = Rig::with(found);
    let (code, shown, errors) = rig.run(&["list", "--identities"]);
    assert_eq!((code, &*errors), (0, ""));
    assert!(shown.contains("synthetic-board") && shown.contains("synthetic-1"));
    assert!(!shown.contains("Trigger"), "{shown}");
    assert!(rig.board().is_safe());

    let (code, output, _) = rig.run(&["list", "--identities", "--json"]);
    let document: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(code, 0, "{document}");
    assert_eq!(document["boards"][0]["serial"], "synthetic-board");
    assert_eq!(
        document["cameras"][1],
        json!({
            "serial": "synthetic-1", "model": "a2A2448-210cm",
            "board_interface_id": "iW-CXP12-Q SN_synthetic-board",
            "port": "0", "cxp_port": 4
        })
    );
    assert!(document.get("supported_frame_trigger_sources").is_none());
    assert_eq!(rig.run(&["list", "--identities", "-v"]).0, 2);

    assert_eq!(rig.board().calls(Step::Identify), 2);
    assert_eq!(rig.board().calls(Step::Discover), 0);
    let (_, full) = rig.json("list");
    assert_eq!(rig.board().calls(Step::Discover), 1);
    assert_eq!(full["cameras"][1]["exposure_us"], 1000.0);
    assert_eq!(full["supported_frame_trigger_sources"], json!(["internal"]));
}

#[test]
fn listing_identities_reports_unsafe_outputs_and_respects_the_lock() {
    let rig = Rig::failing(Step::MakeSafe, Fault::Fail("still high".into()));
    let (code, output, _) = rig.run(&["list", "--identities", "--json"]);
    let document: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(code, 3, "{document}");
    assert_eq!(document["code"], "hardware_unavailable");
    assert_eq!(document["cameras"][0]["serial"], "synthetic-1");
    assert!(
        document["error"]["message"]
            .as_str()
            .unwrap()
            .contains("still high")
    );
    assert!(!rig.board().is_safe());

    let other = File::open(&rig.device).unwrap();
    other.try_lock().unwrap();
    let (code, output, errors) = rig.run(&["list", "--identities"]);
    assert_eq!((code, &*output), (3, ""));
    assert!(errors.contains(UNCHECKED), "{errors}");
}

#[test]
fn a_session_that_fits_is_ready_and_its_exact_rate_is_left_to_the_start() {
    let rig = Rig::new();
    let (code, document) = rig.json("check");
    assert_eq!(code, 0, "{document}");
    let comparisons = document["hardware_comparisons"].as_array().unwrap();
    assert_eq!(comparisons.len(), 52);
    let rate = comparison(&document, "camera1.data_rate_hz");
    assert_eq!(rate["estimated"], true);
    // Estimated readout for 600 lines, with the margin of 0.5 %.
    assert_eq!(rate["actual"], json!({"maximum": 567.35}));
    let (code, shown, errors) = rig.check_text();
    assert_eq!((code, &*errors), (0, ""));
    assert!(shown.starts_with("Recording readiness  READY\n"));
    let note = "  Note: camera2 has other settings now, so `record` checks its exact highest \
                rate when it starts\n";
    assert!(shown.contains(note), "{shown}");
    assert!(rig.board().is_safe());
    assert!(!rig.session.directory.path().join("recordings").exists());
}

#[test]
fn a_board_without_cameras_is_a_good_list_and_no_session() {
    let rig = Rig::with(Inventory {
        cameras: vec![],
        ..inventory()
    });
    let (code, shown, _) = rig.run(&["list"]);
    assert_eq!(code, 0);
    assert!(shown.ends_with("\n\nNo cameras found.\n"), "{shown}");
    let (code, reasons, failed) = rig.check();
    assert_eq!(code, 3);
    assert_eq!(failed, ["camera1.hardware_id", "camera2.hardware_id"]);
    assert!(reasons.contains("no other camera is"), "{reasons}");
}

#[test]
fn the_transfer_clock_and_reference_are_required_before_opening_a_session() {
    let mut low = inventory();
    low.front_reference_high = Ok(false);
    let mut unknown = inventory();
    unknown.front_reference_high = Err(CameraError::Failed("no input reading".into()));
    let reference = "hardware.front_reference_high";
    let clock = "camera1.transfer_clock_hz";
    for (found, name, reason) in [
        (low, reference, "Front GPI1 is low"),
        (unknown, reference, "no input reading"),
        (
            changed_state(|state| state.transfer_clock_hz = Ok(125_000_000)),
            clock,
            "125000000 Hz",
        ),
        (
            changed_state(|state| {
                state.transfer_clock_hz = Err(CameraError::Failed("no clock reading".into()))
            }),
            clock,
            "no clock reading",
        ),
    ] {
        let rig = Rig::with(found);
        let (code, reasons, failed) = rig.check();
        assert_eq!(code, 3);
        assert_eq!(failed, [name]);
        assert!(reasons.contains(reason), "{reasons}");
        assert!(rig.board().is_safe());
        rig.refused(3, reason);
        assert!(rig.board().is_safe());
    }
}

#[test]
fn hardware_that_a_recording_would_refuse_is_named() {
    let without_second = Inventory {
        cameras: vec![inventory().cameras[0].clone()],
        ..inventory()
    };
    let other_board = {
        let mut other = inventory();
        other.board.serial = "other".into();
        other
    };
    let unanswered = || Err(CameraError::Failed("it does not answer".into()));
    let cases = [
        (without_second, "camera2.hardware_id", "only synthetic-1"),
        (other_board, "hardware.board_serial", "only other"),
        (
            changed(|camera| camera.model = "a2A5328-35cm".into()),
            "camera1.model",
            "unsupported camera model a2A5328-35cm of camera1",
        ),
        (
            changed(|camera| camera.state = unanswered()),
            "camera1.capabilities",
            "it does not answer",
        ),
        (
            changed_state(|state| state.ranges.gamma = Err(CameraError::Failed("no gamma".into()))),
            "camera1.gamma",
            "no gamma",
        ),
        (
            changed_state(|state| {
                state.ranges.gain_db = Ok(SettingRange {
                    lowest: 1.0,
                    highest: 2.0,
                    step: None,
                    tolerance: 0.0,
                });
            }),
            "camera1.gain",
            "do not support this session",
        ),
    ];
    for (inventory, name, reason) in cases {
        let (code, reasons, failed) = Rig::with(inventory).check();
        assert_eq!(code, 3, "{name}");
        assert!(failed.iter().any(|one| one == name), "{name}: {failed:?}");
        assert!(reasons.contains(reason), "{name}: {reasons}");
    }
}

/// The camera rounds to its steps and tells them for none of its real numbers. What it
/// rounds only a little is accepted, as at the start of a session.
#[test]
fn values_between_two_steps_are_refused_like_at_the_start() {
    let refused = |change: fn(&mut CameraState), settings: &str| {
        let rig = Rig::with(changed_state(change));
        rig.session
            .change("[camera]\n", &format!("[camera]\n{settings}\n"));
        rig.check().2
    };
    let no_step = |state: &mut CameraState| {
        for range in [
            &mut state.ranges.exposure_time_us,
            &mut state.ranges.black_level,
        ] {
            range.as_mut().unwrap().step = None;
        }
    };
    let none: [&str; 0] = [];
    assert_eq!(
        refused(no_step, "exposure_time_us = 900\nblack_level = 1.0625"),
        none
    );
    assert_eq!(
        refused(no_step, "exposure_time_us = 900.5"),
        ["camera1.exposure_us", "camera2.exposure_us"]
    );
    assert_eq!(
        refused(no_step, "black_level = 1.03"),
        ["camera1.black_level", "camera2.black_level"]
    );
    let coarse = |state: &mut CameraState| {
        let range = state.ranges.gamma.as_mut().unwrap();
        (range.step, range.tolerance) = (Some(0.5), 0.1);
    };
    assert_eq!(refused(coarse, "gamma = 0.8"), none);
    assert_eq!(refused(coarse, "gamma = 0.9"), ["camera1.gamma"]);
}

#[test]
fn a_region_that_leaves_the_sensor_is_refused() {
    let rig = Rig::new();
    rig.session
        .change("[16, 32, 800, 600]", "[1652, 32, 800, 600]");
    let (code, _, failed) = rig.check();
    assert_eq!(code, 3);
    assert_eq!(failed, ["camera1.roi_x_bounds", "camera2.roi_x_bounds"]);
}

#[test]
fn a_rate_above_what_a_link_carries_is_refused_with_the_highest_one() {
    let rig = Rig::new();
    rig.session.change(
        "[16, 32, 800, 600]",
        "[0, 0, 2448, 2048]\npixel_format = \"Mono12\"",
    );
    rig.session
        .change("frame_rate_hz = 125", "frame_rate_hz = 200");
    let (code, shown, _) = rig.check_text();
    assert_eq!(code, 3);
    for part in [
        "NOT READY",
        "camera1 sends 12.0 Gbit/s at 200 Hz",
        "about 166.2 Hz. A smaller readout region or Mono8 allows more",
        "FAIL  camera2.data_rate_hz  (expected 200.0, found at most 166.21, estimated)",
    ] {
        assert!(shown.contains(part), "{part}: {shown}");
    }
}

fn slow_camera_on_another_board() -> Rig {
    let mut found = changed(|camera| camera.link = Ok("CXP6_X1".into()));
    found.board.serial = "other".into();
    Rig::with(found)
}

#[test]
fn check_separates_a_slow_camera_link_from_the_wrong_board() {
    let rig = slow_camera_on_another_board();
    let (code, reasons, failed) = rig.check();
    assert_eq!(code, 3);
    assert!(failed.iter().any(|name| name == "camera1.board"));
    assert!(reasons.contains("only other"), "{reasons}");
    assert!(!reasons.contains("CXP6_X1"), "{reasons}");
    let (_, shown, _) = rig.check_text();
    assert!(
        shown.contains("Note: camera1 is connected with CXP6_X1"),
        "{shown}"
    );
}

#[test]
fn record_separates_a_slow_camera_link_from_the_wrong_board() {
    let rig = slow_camera_on_another_board();
    let output = rig.record().output().unwrap();
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    let events = lines(&output.stdout);
    let error = events.last().unwrap();
    assert_eq!(error["event"], "error");
    let reason = error["message"].as_str().unwrap();
    assert!(reason.contains("only other"), "{reason}");
    assert!(reason.contains("camera1.board"), "{reason}");
    assert!(!reason.contains("CXP6_X1"), "{reason}");
    let warnings = text(&output.stderr);
    assert!(
        warnings.contains("camera1 is connected with CXP6_X1"),
        "{warnings}"
    );
    assert!(!rig.board().has_begun(Step::Open));
}

#[test]
fn an_unknown_pcie_connection_leaves_the_session_ready_with_a_warning() {
    let rig = Rig::with(Inventory {
        connection: None,
        ..inventory()
    });
    let (code, document) = rig.json("check");
    assert_eq!(code, 0);
    let rate = comparison(&document, "hardware.data_rate_hz");
    assert_eq!(rate["passed"], true);
    assert_eq!(rate["actual"], Value::Null);
    let note = rate["note"].as_str().unwrap();
    assert!(note.contains("PCIe") && rig.check_text().1.contains(note));
}

#[test]
fn a_rate_above_what_the_board_passes_on_is_refused() {
    let mut inventory = inventory();
    inventory.connection.as_mut().unwrap().current = PciLink {
        gigatransfers_per_s: 8.0,
        lanes: 1,
    };
    let rig = Rig::with(inventory);
    rig.session
        .change("[16, 32, 800, 600]", "[0, 0, 2448, 2048]");
    let (code, reasons, failed) = rig.check();
    assert_eq!(
        (code, &*failed),
        (3, &["hardware.data_rate_hz".to_owned()][..])
    );
    // 815 MB/s for two images of 5 MB.
    assert!(
        reasons.contains("about 81.2 Hz. A smaller readout region allows more"),
        "{reasons}"
    );
    assert!(reasons.contains("check its slot"), "{reasons}");
}

/// The simulated cameras report 213.7 Hz for the settings that they have.
#[test]
fn a_camera_with_the_settings_of_the_session_tells_its_own_highest_rate() {
    let at = |rate: &str, exposure: &str, sensor_hz: f64| {
        let mut inventory = inventory();
        for camera in &mut inventory.cameras {
            let state = camera.state.as_mut().unwrap();
            state.limits.as_mut().unwrap().sensor_hz = sensor_hz;
        }
        let rig = Rig::with(inventory);
        rig.session.change(
            "roi = [16, 32, 800, 600]",
            &format!("roi = [0, 0, 2448, 2048]\nexposure_time_us = {exposure}"),
        );
        rig.session
            .change("frame_rate_hz = 125", &format!("frame_rate_hz = {rate}"));
        let document = rig.json("check").1;
        let (code, reasons, failed) = rig.check();
        let rate = comparison(&document, "camera1.data_rate_hz").clone();
        (code, reasons, failed, rate)
    };
    let (code, _, _, rate) = at("212", "1000", 213.675);
    assert_eq!(code, 0);
    // With the margin of 0.5 %, and reported instead of estimated.
    assert_eq!(rate["actual"], json!({"maximum": 212.61}));
    assert!(
        rate["estimated"].is_null() && rate["note"].is_null(),
        "{rate}"
    );

    let (code, reasons, failed, _) = at("213", "1000", 213.675);
    assert_eq!(code, 3);
    assert_eq!(failed, ["camera1.data_rate_hz", "camera2.data_rate_hz"]);
    assert!(
        reasons.contains("camera1 cannot deliver 213 Hz"),
        "{reasons}"
    );
    assert!(reasons.contains("at most 212.61 Hz"), "{reasons}");
    // The same readout still limits the rate at a different exposure.
    assert_eq!(at("213", "1001", 213.675).0, 3);
    // A limit that nobody can use is none.
    let (code, reasons, ..) = at("100", "1000", f64::INFINITY);
    assert_eq!(code, 3);
    assert!(
        reasons.contains("unusable BslResultingAcquisitionFrameRate"),
        "{reasons}"
    );
}

#[test]
fn a_board_in_use_is_not_a_missing_one() {
    let rig = Rig::new();
    let other = File::open(&rig.device).unwrap();
    other.try_lock().unwrap();
    let (code, output, errors) = rig.run(&["list"]);
    assert_eq!((code, &*output), (3, ""));
    assert!(
        errors.contains("is in use by another recording or another search"),
        "{errors}"
    );
    assert!(errors.contains(UNCHECKED), "{errors}");
    let (code, reasons, _) = rig.check();
    assert_eq!(code, 3);
    assert!(
        reasons.contains("is in use by another recording"),
        "{reasons}"
    );
    // Nobody has touched it.
    assert!(!rig.board().is_safe());
}

fn force_abnormal_exit(rig: &mut Rig) {
    use std::os::unix::fs::PermissionsExt;
    let wrapper = rig.session.directory.path().join("wrapper");
    fs::write(
        &wrapper,
        "#!/bin/sh\n\"$SIMULATED_CAMERAS\" \"$@\"\nexit 9\n",
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    rig.program = wrapper.to_str().unwrap().to_owned();
}

#[test]
fn a_search_that_exits_abnormally_after_its_answer_is_for_display_only() {
    let mut rig = Rig::new();
    force_abnormal_exit(&mut rig);
    let (code, document) = rig.json("list");
    assert_eq!(
        (code, &document["code"]),
        (3, &json!("discovery_failed")),
        "{document}"
    );
    assert_eq!(document["cameras"].as_array().unwrap().len(), 2);
    let message = document["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("code 9") && !message.contains(UNCHECKED),
        "{message}"
    );
    assert!(rig.board().is_safe());

    let (code, document) = rig.json("check");
    assert_eq!(
        (code, &document["code"]),
        (3, &json!("discovery_failed")),
        "{document}"
    );
    assert!(
        !document["hardware_comparisons"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let record = &document["operations"]["record"];
    assert_ne!(record["status"], "ready");
    assert!(
        record["reasons"].to_string().contains("code 9"),
        "{document}"
    );
    // A recording needs a verified long-lived helper. The shell wrapper
    // fails that check before it can exchange greetings or survey the board.
    rig.refused_before_survey(
        rig.record(),
        "cannot verify the identity of the camera process",
    );
}

#[test]
fn a_search_that_exits_abnormally_keeps_both_the_failure_and_the_output_warning() {
    let mut rig = Rig::failing(Step::MakeSafe, Fault::Fail("still high".into()));
    force_abnormal_exit(&mut rig);
    let warning = "Front GPO1) may still be on: still high. Switch off";
    let failure = "code 9 after reporting the search result";
    for command in ["list", "check"] {
        let (code, document) = rig.json(command);
        assert_eq!(
            (code, &document["code"]),
            (3, &json!("discovery_failed")),
            "{document}"
        );
        let message = document["error"]["message"].as_str().unwrap();
        assert!(
            message.contains(failure) && message.contains(warning),
            "{message}"
        );
        if command == "list" {
            assert_eq!(document["cameras"].as_array().unwrap().len(), 2);
        } else {
            assert!(
                !document["hardware_comparisons"]
                    .as_array()
                    .unwrap()
                    .is_empty()
            );
            let record = &document["operations"]["record"];
            assert_ne!(record["status"], "ready");
            let reasons = record["reasons"].to_string();
            assert!(
                reasons.contains(failure) && reasons.contains(warning),
                "{document}"
            );
        }
    }
    assert!(!rig.board().is_safe());
    rig.refused_before_survey(
        rig.record(),
        "cannot verify the identity of the camera process",
    );
}

/// What was found is shown nevertheless.
#[test]
fn outputs_that_are_not_safe_are_a_problem_of_every_result() {
    let mut rig = Rig::failing(Step::MakeSafe, Fault::Fail("it stays high".into()));
    let problem = "the acknowledgement (Front GPO1) may still be on: it stays high. Switch off";
    let (code, shown, errors) = rig.run(&["list"]);
    assert_eq!(code, 3);
    assert!(
        shown.contains("synthetic-2") && errors.contains(problem),
        "{errors}"
    );
    let (code, document) = rig.json("list");
    assert_eq!(
        (code, &document["code"]),
        (3, &json!("hardware_unavailable"))
    );
    assert_eq!(document["cameras"].as_array().unwrap().len(), 2);
    let message = document["error"]["message"].as_str().unwrap();
    assert!(message.contains(problem), "{message}");
    let (code, document) = rig.json("check");
    assert_eq!(
        (code, &document["code"]),
        (3, &json!("hardware_unavailable"))
    );
    let (code, reasons, failed) = rig.check();
    assert_eq!((code, failed.len()), (3, 0));
    assert!(reasons.contains(problem), "{reasons}");
    // The report can go to a file that nobody reads.
    let (code, _, errors) = rig.check_text();
    assert!(code == 3 && errors.contains(problem), "{errors}");
    // It also comes with a failure of the session file.
    let rate = "frame_rate_hz = 125";
    rig.session.change(rate, "frame_rate_hz = 1250");
    let (code, _, errors) = rig.check_text();
    assert_eq!(code, 2, "the exposure takes longer than the period");
    assert!(
        errors.contains("exposure") && errors.contains(problem),
        "{errors}"
    );
    rig.session.change("frame_rate_hz = 1250", rate);

    // Also if nothing was found.
    let fault = PlannedFault::new(Step::Discover, Fault::Crash);
    rig.script.faults.push(fault);
    for command in ["list", "check"] {
        let (code, document) = rig.json(command);
        assert_eq!((code, &document["code"]), (3, &json!("discovery_failed")));
        let message = document["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("signal 6") && message.contains(problem),
            "{message}"
        );
    }
    rig.session.change(rate, "frame_rate_hz = 1250");
    let (code, _, errors) = rig.check_text();
    assert_eq!(code, 2, "the exposure takes longer than the period");
    assert!(
        errors.contains("exposure") && errors.contains(problem),
        "{errors}"
    );
}

#[test]
fn a_search_that_fails_says_what_is_known_about_the_outputs() {
    // Two boards, for which the library has these words.
    let two = "expected one frame grabber, found 2, remove the others from the computer";
    let rig = Rig::failing(Step::Discover, Fault::Fail(two.into()));
    let (code, _, errors) = rig.run(&["list"]);
    assert_eq!(code, 3);
    assert_eq!(errors, format!("Hardware discovery failed: {two}\n"));
    assert!(rig.board().is_safe());

    let crashed = Rig::failing(Step::Discover, Fault::Crash);
    let (code, _, errors) = crashed.run(&["list"]);
    assert_eq!(code, 3);
    assert!(errors.contains("ended by signal 6"), "{errors}");
    // The cleanup after it has succeeded.
    assert!(
        crashed.board().is_safe() && !errors.contains("outputs"),
        "{errors}"
    );

    // The process fails before it has opened the board.
    let early = Rig::new();
    let other = File::open(early.script.board.as_ref().unwrap()).unwrap();
    other.try_lock().unwrap();
    for command in ["list", "check"] {
        let (code, document) = early.json(command);
        assert_eq!(code, 3);
        let message = document["error"]["message"].as_str().unwrap();
        assert!(message.contains("another process uses"), "{message}");
        assert!(message.contains(UNCHECKED), "{message}");
    }
}

#[test]
fn a_missing_camera_program_or_board_leaves_the_outputs_unknown() {
    let mut rig = Rig::new();
    rig.program = "/no/such/program".into();
    for command in ["list", "check"] {
        let (code, document) = rig.json(command);
        assert_eq!(code, 3);
        let message = document["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("cannot start the camera program"),
            "{message}"
        );
        assert!(message.contains(UNCHECKED), "{message}");
    }
    let mut rig = Rig::new();
    rig.device = "/no/such/board".into();
    let (code, _, errors) = rig.run(&["list"]);
    assert_eq!(code, 3);
    assert!(
        errors.contains("check that its driver is loaded"),
        "{errors}"
    );
    assert!(errors.contains(UNCHECKED), "{errors}");
}

#[test]
fn a_failed_discovery_shows_recent_camera_output_unless_verbose() {
    let mut rig = Rig::new();
    rig.script.faults = vec![
        PlannedFault::new(Step::Discover, Fault::Print(50)),
        PlannedFault::new(Step::Discover, Fault::Slow(Duration::from_secs(3))),
        PlannedFault::new(Step::Discover, Fault::Print(200)),
        PlannedFault::new(Step::Discover, Fault::Fail("search failed".into())),
    ];
    for (arguments, count) in [
        (&["list"][..], 4),
        (&["list", "--verbose"][..], 6),
        (&["record", "--config", &rig.session.config][..], 4),
    ] {
        let (code, shown, errors) = rig.run(arguments);
        assert_eq!(code, 3, "{shown}\n{errors}");
        assert!(!shown.contains("vvvv"));
        assert_eq!(
            errors.matches("Camera program: vvv").count(),
            count,
            "{errors}"
        );
    }
}

#[test]
fn what_the_library_prints_explains_a_failure() {
    let mut rig = Rig::failing(Step::Discover, Fault::Print(20));
    let printed = |rig: &Rig, arguments: &[&str]| rig.run(arguments).2.contains("Camera program: ");
    assert!(!printed(&rig, &["list"]) && printed(&rig, &["list", "--verbose"]));
    let fault = PlannedFault::new(Step::Discover, Fault::Fail("synthetic".into()));
    rig.script.faults.push(fault);
    let (code, _, errors) = rig.run(&["list"]);
    assert_eq!(code, 3);
    assert!(errors.contains("Camera program: "), "{errors}");
}

#[test]
fn ctrl_c_waits_for_the_end_of_the_search() {
    let slow = || Rig::failing(Step::Discover, Fault::Slow(Duration::from_millis(800)));
    for (signal, command) in [
        (Signal::INT, "list"),
        (Signal::INT, "check"),
        (Signal::TERM, "list"),
    ] {
        let rig = slow();
        let mut arguments = vec![command];
        if command == "check" {
            arguments.extend(["--config", &rig.session.config]);
        }
        let mut child = rig.command(&arguments);
        let child = child.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = child.spawn().unwrap();
        while !rig.board().has_begun(Step::Discover) {
            assert_eq!(child.try_wait().unwrap(), None, "it ended without a search");
            thread::sleep(Duration::from_millis(5));
        }
        // `timeout` passes it on.
        let id = Pid::from_child(&child);
        kill_process(id, signal).unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(130), "{output:?}");
        assert!(output.stdout.is_empty());
        assert!(text(&output.stderr).contains("interrupted"), "{output:?}");
        assert!(rig.board().is_safe());
    }
}

impl Rig {
    fn record(&self) -> Command {
        self.command(&["record", "--config", &self.session.config, "--json"])
    }

    fn refused(&self, code: i32, reason: &str) {
        self.refused_command(self.record(), code, &[reason]);
    }

    fn refused_before_survey(&self, command: Command, reason: &str) -> Output {
        let before = self.board();
        let output = self.refused_command(command, 3, &[reason, UNCHECKED]);
        assert_eq!(self.board(), before);
        output
    }

    fn refused_command(&self, mut command: Command, code: i32, reasons: &[&str]) -> Output {
        let output = command.output().unwrap();
        let board = self.board();
        let diagnostics = || format!("expected {reasons:?}\n{board:?}\n{output:?}");
        assert_eq!(output.status.code(), Some(code), "{}", diagnostics());
        let events = lines(&output.stdout);
        let error = events
            .last()
            .unwrap_or_else(|| panic!("missing refusal event\n{}", diagnostics()));
        assert_eq!(error["event"], "error", "{}", diagnostics());
        assert_eq!(error["exit_code"], code, "{}", diagnostics());
        let message = error["message"].as_str();
        for &reason in reasons {
            assert!(
                message.is_some_and(|text| text.contains(reason)),
                "missing {reason:?} in JSON\n{}",
                diagnostics()
            );
            assert!(
                text(&output.stderr).contains(reason),
                "missing {reason:?} on stderr\n{}",
                diagnostics()
            );
        }
        assert!(
            !self.session.directory.path().join("recordings").exists(),
            "{}",
            diagnostics()
        );
        assert!(!board.has_begun(Step::Open), "{}", diagnostics());
        output
    }
}

#[test]
fn check_and_record_explain_an_enabled_rate_limit_before_changing_settings() {
    let rig = Rig::with(changed_state(|state| {
        state.settings.acquisition_frame_rate_enable = Ok(true);
        let limits = state.limits.as_mut().unwrap();
        limits.sensor_hz = 100.0;
        limits.link_hz = 100.0;
    }));
    rig.session.change(
        "roi = [16, 32, 800, 600]",
        "roi = [0, 0, 2448, 2048]\nexposure_time_us = 1000",
    );
    rig.session
        .change("pre_trigger_frames = 40", "pre_trigger_frames = 0");
    rig.session
        .change("post_trigger_frames = 85", "post_trigger_frames = 1");
    let (code, reasons, failed) = rig.check();
    assert_eq!(code, 3);
    assert_eq!(failed, ["camera1.data_rate_hz"]);
    let reason = "AcquisitionFrameRateEnable is on";
    assert!(reasons.contains(reason), "{reasons}");
    rig.refused_command(rig.record(), 3, &[reason, "100 Hz", "99.5 Hz", "125 Hz"]);
    assert!(rig.board().is_safe());
}

#[test]
fn record_refuses_rate_exposure_and_format_before_creating_a_run() {
    fn refuse_after_survey(rig: &Rig, reason: &str) {
        // The recorder can reserve the image pool during the survey. A full
        // window would request over 1.5 GiB just to reject the frame rate.
        rig.session
            .change("pre_trigger_frames = 40", "pre_trigger_frames = 0");
        rig.session
            .change("post_trigger_frames = 85", "post_trigger_frames = 1");
        rig.refused(3, reason);
        let board = rig.board();
        assert!(
            board.has_begun(Step::Discover) && board.is_safe(),
            "{board:?}"
        );
    }

    let rig = Rig::new();
    rig.session.change(
        "roi = [16, 32, 800, 600]",
        "roi = [0, 0, 2448, 2048]\nexposure_time_us = 1000",
    );
    rig.session
        .change("frame_rate_hz = 125", "frame_rate_hz = 213");
    refuse_after_survey(&rig, "212.61 Hz");
    let rig = Rig::new();
    rig.session
        .change("[camera]", "[camera]\nexposure_time_us = 900.5");
    refuse_after_survey(&rig, "increment");
    let rig = Rig::with(changed_state(|state| {
        state.pixel_formats = Ok(vec![cam_recorder_model::PixelFormat::Mono12])
    }));
    refuse_after_survey(&rig, "Mono12");
    let rig = Rig::new();
    rig.session
        .change("frame_rate_hz = 125", "frame_rate_hz = 1250");
    rig.refused(2, "exposure");
}

#[test]
fn record_reports_a_busy_board_and_unsafe_outputs() {
    let rig = Rig::new();
    let other = File::open(&rig.device).unwrap();
    other.try_lock().unwrap();
    rig.refused(3, "in use by another recording");
    let rig = Rig::failing(Step::MakeSafe, Fault::Fail("still high".into()));
    rig.refused(3, "Front GPO1");
    assert!(rig.board().has_begun(Step::CleanUp));
}
