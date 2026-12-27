//! `list`: the connected hardware.

use crate::{Cameras, Inventory};
use cam_recorder_cli::{ColorArgument, console};
use cam_recorder_events::{Outcome, json_document};
use clap::Args;
use serde::Serialize;
use std::process::ExitCode;

/// List connected frame grabbers and cameras without changing them
///
/// The number of a camera is that of its CXP connector, as printed on the
/// bracket of the frame grabber.
#[derive(Args)]
pub(crate) struct Arguments {
    /// Print one JSON document
    #[arg(long, conflicts_with = "verbose")]
    json: bool,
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
    inventory: &'a Inventory,
    supported_frame_trigger_sources: [&'static str; 1],
}

pub(crate) fn run(arguments: &Arguments, cameras: &mut impl Cameras) -> ExitCode {
    let ColorArgument { color } = arguments.color;
    let mut camera_output = String::new();
    let found = cameras.inventory(&mut camera_output);
    if found.is_err() || arguments.verbose {
        console::show_camera_output(&camera_output);
    }
    let mut inventory = match found {
        Ok(inventory) => inventory,
        Err(error) => {
            let failure = error.into_failure("Hardware discovery interrupted");
            return console::fail(&failure, arguments.json, color);
        }
    };
    inventory.sort();
    let text = if arguments.json {
        json_document(&Document {
            outcome: Outcome::Ok,
            inventory: &inventory,
            supported_frame_trigger_sources: ["internal"],
        })
    } else {
        inventory.text(arguments.verbose, console::style(color))
    };
    console::report(Outcome::Ok, &text)
}
