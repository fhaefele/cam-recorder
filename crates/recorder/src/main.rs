#![deny(clippy::print_stdout, clippy::print_stderr)]

use cam_recorder::ConnectedCameras;
use std::{env, ffi::OsString, process::ExitCode};

fn main() -> ExitCode {
    let arguments: Vec<OsString> = env::args_os().skip(1).collect();
    cam_recorder::run(&arguments, &mut ConnectedCameras::of_this_recorder())
}
