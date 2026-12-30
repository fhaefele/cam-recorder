//! Simulated cameras for tests of the recorder.
//!
//! They stand behind the same traits as real cameras, in the same process with
//! the same threads and messages. A [`Script`] tells what goes wrong and when.
//!
//! # Use in other packages
//!
//! Cargo builds a program only for the tests of its own package. A package that
//! tests the recorder adds a program of its own, whose `main` only calls [`run`],
//! and passes [`Script::into_argument`] as the first argument.

mod board;
mod cameras;
mod inventory;
mod picture;
mod replay;
mod script;
mod timings;

use std::env;

pub use board::Board;
pub use cameras::{
    FIRST_PULSE_COUNT, JITTER_NS, SimulatedCameras, SimulatedDriver, SimulatedImage, TOLERANCE,
    TRANSFER_ERROR, readout_us,
};
pub use inventory::inventory;
pub use picture::{sample, stored};
pub use replay::{MAX_SOURCE_BYTES, MAX_SOURCES, Source, inspect_sources, run_debug};
pub use script::{
    DifferentSetting, Fault, Incident, Moment, Pace, PlannedFault, Script, Setting, Step,
};

/// The `main` of a camera program with simulated cameras.
///
/// The first argument is a script. Without one the cameras have no fault.
pub fn run() -> ! {
    let arguments: Vec<_> = env::args().skip(1).collect();
    let arguments = match &arguments[..] {
        [rest @ .., option, _] if option == cam_recorder_camera_protocol::IDENTITIES_ARGUMENT => {
            rest
        }
        [rest @ .., _] => rest,
        [] => &[],
    };
    let script = match arguments {
        [script] => Script::from_argument(script).unwrap_or_else(|error| {
            eprintln!("the script is wrong: {error}");
            std::process::exit(2)
        }),
        _ => Script::default(),
    };
    cam_recorder_camera_process::run(SimulatedDriver::new(script))
}
