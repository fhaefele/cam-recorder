#![deny(clippy::print_stdout, clippy::print_stderr)]

use cam_recorder::{
    Cameras, Controls, DiscoveryError, FinishedSession, HardwareFindings, Inventory, RecordError,
};
use cam_recorder_config::LoadedSession;
use cam_recorder_events::RecordStatus;
use std::{env, ffi::OsString, process::ExitCode};

/// No command can use cameras until the camera process is connected here.
struct NotConnected;

const REASON: &str = "this version cannot use cameras yet";

impl Cameras for NotConnected {
    fn inventory(&mut self, _: &mut String) -> Result<Inventory, DiscoveryError> {
        Err(DiscoveryError::Failed(REASON.into()))
    }

    fn compare(
        &mut self,
        _: &LoadedSession,
        _: &mut String,
    ) -> Result<HardwareFindings, DiscoveryError> {
        Err(DiscoveryError::Failed(REASON.into()))
    }

    fn record(
        &mut self,
        _: LoadedSession,
        _: Controls<'_>,
        _: &mut RecordStatus,
    ) -> Result<FinishedSession, RecordError> {
        Err(DiscoveryError::Failed(REASON.into()).into())
    }
}

fn main() -> ExitCode {
    let arguments: Vec<OsString> = env::args_os().skip(1).collect();
    cam_recorder::run(&arguments, &mut NotConnected)
}
