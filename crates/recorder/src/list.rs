//! `list`: the connected hardware.

use crate::{Cameras, Inventory, Searched, cameras::unsafe_outputs, session::Message};
use cam_recorder_cli::{ColorArgument, console};
use cam_recorder_events::{Outcome, json_document};
use clap::Args;
use serde::Serialize;
use std::process::ExitCode;

/// List connected frame grabbers and cameras
///
/// No setting of a camera is written. But looking at the cameras opens the frame
/// grabber, which stops its pulses, sets its outputs to ground and resets its
/// trigger settings. An exposure below 121 us can be 121 us afterwards.
///
/// So this is refused while any other program has the frame grabber open, such as
/// another recorder or a tool of Basler.
///
/// The number of a camera is that of its CXP connector, as printed on the
/// bracket of the frame grabber.
#[derive(Args)]
pub(crate) struct Arguments {
    /// Print one JSON document
    #[arg(long, conflicts_with = "verbose")]
    json: bool,
    /// Scan for identities and ports only. Skip camera settings and capabilities.
    /// This still opens the board and verifies its outputs.
    #[arg(long, conflicts_with = "verbose")]
    identities: bool,
    /// Also show identifiers, trigger capabilities and current trigger routes
    #[arg(short, long)]
    verbose: bool,
    #[command(flatten)]
    color: ColorArgument,
}

#[derive(Serialize)]
struct Document<'a> {
    #[serde(flatten)]
    outcome: Outcome,
    #[serde(flatten)]
    inventory: Listing<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<Message<'a>>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Listing<'a> {
    Full {
        #[serde(flatten)]
        inventory: &'a Inventory,
        supported_frame_trigger_sources: [&'static str; 1],
    },
    Identities {
        boards: &'a [crate::Board],
        cameras: Vec<Identity<'a>>,
    },
}

/// Omit unrequested facts, especially capabilities that would otherwise read as false.
#[derive(Serialize)]
struct Identity<'a> {
    serial: &'a str,
    model: &'a str,
    board_interface_id: &'a str,
    port: &'a str,
    cxp_port: Option<u32>,
}

pub(crate) fn run(arguments: &Arguments, cameras: &mut impl Cameras) -> ExitCode {
    let ColorArgument { color } = arguments.color;
    let mut camera_output = String::new();
    let found = Searched::wait_for("Hardware discovery interrupted", || {
        if arguments.identities {
            cameras.identities(&mut camera_output)
        } else {
            cameras.inventory(&mut camera_output, arguments.verbose)
        }
    });
    console::show_camera_output(
        &camera_output,
        arguments.verbose,
        !found
            .as_ref()
            .is_ok_and(|report| report.failure.is_none() && report.outputs.is_none()),
    );
    let report = match found {
        Ok(report) => report,
        Err(failure) => return console::fail(&failure, arguments.json, color),
    };
    let mut inventory = report.data;
    let problem = report
        .failure
        .or_else(|| report.outputs.map(unsafe_outputs));
    let outcome = problem.as_ref().map_or(Outcome::Ok, |it| it.outcome);
    inventory.sort();
    let text = if arguments.json {
        let inventory = if arguments.identities {
            Listing::Identities {
                boards: &inventory.boards,
                cameras: inventory
                    .cameras
                    .iter()
                    .map(|camera| Identity {
                        serial: &camera.serial,
                        model: &camera.model,
                        board_interface_id: &camera.board_interface_id,
                        port: &camera.port,
                        cxp_port: camera.cxp_port,
                    })
                    .collect(),
            }
        } else {
            Listing::Full {
                inventory: &inventory,
                supported_frame_trigger_sources: ["internal"],
            }
        };
        json_document(&Document {
            outcome,
            inventory,
            error: problem.as_ref().map(Message::of),
        })
    } else {
        inventory.text(
            arguments.verbose,
            arguments.identities,
            console::style(color),
        )
    };
    match problem {
        None => console::report(outcome, &text),
        Some(problem) => console::fail_with_report(&problem, &text, arguments.json, color),
    }
}
