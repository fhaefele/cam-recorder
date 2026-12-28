//! `cam-recorder` with invented cameras.
//!
//! It runs the real commands with their output and exit codes in a process of
//! its own, so that tests can close or stall its pipes. `record` stores its log
//! and its recordings like the recorder, but without images. The variable
//! `SIMULATION` changes what happens, see [`Scenario`].
//!
//! With the variable `CAMERA_PROGRAM` it uses that program for its cameras, like the
//! recorder does. `CAMERA_SCRIPT` is the first argument of it, and `BOARD` a file that
//! stands for the frame grabber.
//!
//! This is a stand-in for the tests of the commands, not a model of a recording
//! session. Unlike the recorder, its session
//!
//! - makes its recordings from a plan, also if no input is enabled
//! - notices a stop only between two recordings, and calls one that comes during
//!   the last recording Ctrl+C
//! - waits for disks and for the terminal of the keyboard without noticing a stop
//! - fails, if a scenario wants that, only after its log is complete
//! - does not notice that its run directory was moved.
#![deny(clippy::print_stdout, clippy::print_stderr)]

mod session;

use cam_recorder::{
    Board, Camera, Cameras, Capabilities, Comparison, ConnectedCameras, Controls, DiscoveryError,
    FinishedSession, FrameTriggerCapabilities, GpioRouting, HardwareFindings, Inventory,
    NumericRange, RecordError, RecordProblem, Searched, required_comparisons,
};
use cam_recorder_camera_supervisor::CameraProgram;
use cam_recorder_config::LoadedSession;
use cam_recorder_events::RecordStatus;
use cam_recorder_requests::Keyboard;
use rustix::process::{DumpableBehavior, set_dumpable_behavior};
use serde_json::json;
use std::{
    collections::BTreeMap, env, ffi::OsString, io, process::ExitCode, thread, time::Duration,
};

/// Looks like an event, because that is the worst that a library can print.
const VENDOR_LINES: &str = "NOTICE\u{1b}[2J board 0 opened\n{\"event\": \"finished\"}\n";
const INTERFACE: &str = "SYN-Quad SN_5a5a0001";

struct Simulated {
    scenario: Scenario,
}

/// The words of `SIMULATION`.
struct Scenario(String);

impl Scenario {
    fn has(&self, word: &str) -> bool {
        self.0.split_whitespace().any(|own| own == word)
    }

    fn number(&self, name: &str) -> Option<u64> {
        let mut words = self.0.split_whitespace();
        let value = words.find_map(|own| own.strip_prefix(name)?.strip_prefix('='))?;
        value.parse().ok()
    }
}

impl Simulated {
    fn discover(&self, camera_output: &mut String) -> Result<(), DiscoveryError> {
        camera_output.push_str(VENDOR_LINES);
        if self.scenario.has("interrupted") {
            Err(DiscoveryError::Interrupted)
        } else if self.scenario.has("no-driver") {
            Err(DiscoveryError::Failed("the driver is not loaded".into()))
        } else {
            Ok(())
        }
    }

    fn inventory(&self, camera_output: &mut String) -> Result<Inventory, DiscoveryError> {
        self.discover(camera_output)?;
        if self.scenario.has("nothing-connected") {
            return Ok(Inventory::default());
        }
        let board = Board {
            serial: "5a5a0001".into(),
            interface_id: INTERFACE.into(),
            model: "SYN-Quad".into(),
            applet: "SynArea".into(),
        };
        let unplugged = Camera {
            cxp_port: None,
            device_id: None,
            capabilities: None,
            exposure_us: None,
            frame_trigger_capabilities: FrameTriggerCapabilities {
                internal_generator: false,
                external_input: false,
            },
            gpio_routing: GpioRouting::default(),
            ..camera("syn-c", 3)
        };
        Ok(Inventory {
            boards: vec![board],
            cameras: vec![unplugged, camera("syn-b", 2), camera("syn-a", 1)],
        })
    }

    fn compare(
        &self,
        session: &LoadedSession,
        camera_output: &mut String,
    ) -> Result<HardwareFindings, DiscoveryError> {
        self.discover(camera_output)?;
        let settings = session.session.settings();
        let is_missing =
            |name: &str| self.scenario.has("camera-missing") && name.starts_with("camera2.");
        let mut findings = HardwareFindings::default();
        for name in required_comparisons(settings) {
            let camera = settings.cameras.iter().find_map(|(camera, settings)| {
                (name == format!("{camera}.hardware_id")).then_some(&settings.hardware_id)
            });
            let passed = !is_missing(&name);
            if !passed && camera.is_none() {
                continue;
            }
            // Everything but the serial number of a camera fits without a value.
            let expected = camera.map_or(json!("synthetic"), |id| json!(id));
            let actual = if passed { json!([expected]) } else { json!([]) };
            let comparison = Comparison::new(name, expected, actual, passed);
            findings.comparisons.push(comparison);
        }
        for (name, camera) in &settings.cameras {
            if !is_missing(&format!("{name}.")) {
                findings
                    .buffer_counts
                    .insert(camera.hardware_id.clone(), 10);
            }
        }
        Ok(findings)
    }
}

/// The scenarios leave the outputs alone.
fn searched<T>(found: Result<T, DiscoveryError>) -> Searched<T> {
    Searched {
        found,
        display_only: None,
        outputs: None,
    }
}

impl Cameras for Simulated {
    fn inventory(&mut self, camera_output: &mut String, _: bool) -> Searched<Inventory> {
        searched(Self::inventory(self, camera_output))
    }

    fn compare(
        &mut self,
        session: &LoadedSession,
        camera_output: &mut String,
        _: bool,
    ) -> Searched<HardwareFindings> {
        searched(Self::compare(self, session, camera_output))
    }

    fn record(
        &mut self,
        session: LoadedSession,
        controls: Controls<'_>,
        status: &mut RecordStatus,
    ) -> Result<FinishedSession, RecordError> {
        let recording = &session.session.settings().recording;
        let problem =
            |error: &dyn ToString| RecordError::new(RecordProblem::Other, error.to_string());
        let keyboard = recording
            .keyboard_enabled
            .then(|| Keyboard::open(io::stdin(), &recording.keyboard_binding, controls.signals))
            .transpose()
            .map_err(|error| problem(&error))?;
        let mut camera_output = String::new();
        let discovered = self.discover(&mut camera_output);
        status.camera_output(&camera_output, discovered.is_err());
        discovered?;
        for number in 1..=self.scenario.number("camera-lines").unwrap_or(0) {
            status.camera_output(&format!("line {number} {}", "x".repeat(100)), true);
        }
        if let Some(bytes) = self.scenario.number("camera-bytes") {
            status.camera_output(&"\u{1b}".repeat(bytes as usize), true);
        }
        if self.scenario.has("aborts") {
            // No report of the system about a crash that is wanted.
            let _ = set_dumpable_behavior(DumpableBehavior::NotDumpable);
            called_by_a_library();
        }
        let plan = session::Plan {
            segments: self.scenario.number("segments").unwrap_or(1),
            last_is_invalid: self.scenario.has("last-invalid"),
            has_totals: !self.scenario.has("no-totals"),
            waits_for_stop: self.scenario.has("until-stop"),
            pause: Duration::from_millis(self.scenario.number("pause-ms").unwrap_or(0)),
        };
        let at_the_end = || {
            for _ in 0..self.scenario.number("worker-panics").unwrap_or(0) {
                let worker = thread::Builder::new().name("worker".into());
                let worker = worker.spawn(|| panic!("a synthetic\n\u{1b}[2Jfault"));
                let joined = worker.map(thread::JoinHandle::join);
                assert!(matches!(joined, Ok(Err(_))));
            }
        };
        let finished = session::record(&session, &plan, &controls.inputs, at_the_end, status);
        let finished = finished.map_err(|error| problem(&error))?;
        assert!(!self.scenario.has("panics"), "a synthetic fault");
        // The recordings are complete, whatever the terminal says.
        drop(keyboard);
        if self.scenario.has("cameras-lost") {
            let reason = "the cameras did not come back";
            return Err(RecordError::new(RecordProblem::Acquisition, reason));
        }
        Ok(finished)
    }
}

/// Rust ends the process if a function that C can call panics.
extern "C" fn called_by_a_library() {
    panic!("a synthetic fault in a callback");
}

fn camera(serial: &str, port: u32) -> Camera {
    let range = |minimum, maximum, increment| NumericRange {
        minimum,
        maximum,
        increment,
    };
    Camera {
        serial: serial.into(),
        model: "SYN-5MP".into(),
        friendly_name: format!("SYN-5MP ({serial})"),
        board_interface_id: INTERFACE.into(),
        port: (port - 1).to_string(),
        gpio_routing: GpioRouting {
            area_trigger_mode: Some("generator".into()),
            cxp_link_trigger_source: Some("trgtolink".into()),
            trigger_state: Some("active".into()),
            ..GpioRouting::default()
        },
        frame_trigger_capabilities: FrameTriggerCapabilities {
            internal_generator: true,
            external_input: false,
        },
        image_shape: Some([2048, 2448]),
        pixel_format: Some("Mono8".into()),
        exposure_us: Some(3000.0),
        allocated_buffer_count: Some(10),
        cxp_port: Some(port),
        device_id: Some(format!("{serial}-SynArea-{}", port - 1)),
        capabilities: Some(Capabilities {
            pixel_formats: vec!["Mono8".into(), "Mono12".into()],
            numeric: BTreeMap::from([
                ("exposure_us".into(), range(1.0, 10_000_000.0, Some(1.0))),
                ("frame_rate_hz".into(), range(1.0, f64::INFINITY, None)),
            ]),
            boolean: vec!["reverse_x".into()],
        }),
    }
}

fn main() -> ExitCode {
    let arguments: Vec<OsString> = env::args_os().skip(1).collect();
    if let Some(path) = env::var_os("CAMERA_PROGRAM") {
        let program = CameraProgram {
            path: path.into(),
            arguments: env::var_os("CAMERA_SCRIPT").into_iter().collect(),
            environment: Vec::new(),
        };
        let board = env::var_os("BOARD").unwrap_or_default();
        let mut cameras = ConnectedCameras::with(program, board.into());
        return cameras.run(&arguments);
    }
    let scenario = Scenario(env::var("SIMULATION").unwrap_or_default());
    // Such as a library that has much to do before the process can end.
    let late = scenario.number("late-end-ms").map(Duration::from_millis);
    let exit_code = cam_recorder::run(&arguments, &mut Simulated { scenario });
    thread::sleep(late.unwrap_or_default());
    exit_code
}
