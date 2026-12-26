//! `cam-recorder` with invented cameras.
//!
//! It runs the real commands with their output and exit codes in a process of
//! its own, so that tests can close or stall its pipes. `record` stores its log
//! and its recordings like the recorder, but without images. The variable
//! `SIMULATION` changes what happens, see [`Scenario`].
#![deny(clippy::print_stdout, clippy::print_stderr)]

mod session;

use cam_recorder::{
    Board, Camera, Cameras, Capabilities, Comparison, DiscoveryError, FinishedSession,
    FrameTriggerCapabilities, GpioRouting, HardwareFindings, Inventory, NumericRange, RecordError,
    RecordProblem,
};
use cam_recorder_config::LoadedSession;
use cam_recorder_events::RecordStatus;
use serde_json::json;
use std::{collections::BTreeMap, env, ffi::OsString, process::ExitCode};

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
}

impl Cameras for Simulated {
    fn inventory(&mut self, camera_output: &mut String) -> Result<Inventory, DiscoveryError> {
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
        &mut self,
        session: &LoadedSession,
        camera_output: &mut String,
    ) -> Result<HardwareFindings, DiscoveryError> {
        self.discover(camera_output)?;
        let mut findings = HardwareFindings::default();
        for (name, camera) in &session.session.settings().cameras {
            let found = !self.scenario.has("camera-missing") || name.to_string() == "camera1";
            let actual = if found {
                json!([camera.hardware_id])
            } else {
                json!([])
            };
            findings.comparisons.push(Comparison {
                name: format!("{name}.hardware_id"),
                expected: camera.hardware_id.clone().into(),
                actual,
                passed: found,
                exclusive_minimum: None,
                unit: None,
            });
            if found {
                findings
                    .buffer_counts
                    .insert(camera.hardware_id.clone(), 10);
            }
        }
        Ok(findings)
    }

    fn record(
        &mut self,
        session: LoadedSession,
        status: &mut RecordStatus,
    ) -> Result<FinishedSession, RecordError> {
        let mut camera_output = String::new();
        let discovered = self.discover(&mut camera_output);
        status.camera_output(&camera_output);
        discovered?;
        let segments = self.scenario.number("segments").unwrap_or(1);
        let invalid = self.scenario.has("last-invalid");
        let failed = |error: Box<dyn std::error::Error>| {
            RecordError::new(RecordProblem::Other, error.to_string())
        };
        let finished = session::record(&session, segments, invalid, status).map_err(failed)?;
        if self.scenario.has("cameras-lost") {
            let reason = "the cameras did not come back";
            return Err(RecordError::new(RecordProblem::Acquisition, reason));
        }
        Ok(finished)
    }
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
    let scenario = Scenario(env::var("SIMULATION").unwrap_or_default());
    cam_recorder::run(&arguments, &mut Simulated { scenario })
}
