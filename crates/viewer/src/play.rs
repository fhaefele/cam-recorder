//! Playing recordings in the browser.

use cam_recorder_cli::{ColorArgument, console, path};
use cam_recorder_events::{Failure, Outcome};
use clap::{ArgGroup, Args};
use std::{convert::Infallible, path::PathBuf, process::ExitCode};

#[derive(Args)]
#[group(skip)]
pub(crate) struct Arguments {
    #[command(flatten)]
    sources: Sources,
    #[command(flatten)]
    access: Access,
    #[command(flatten)]
    color: ColorArgument,
}

/// The recordings to play.
#[derive(Args)]
#[group(skip)]
#[command(group = ArgGroup::new("recordings")
    .args(["files", "directory"])
    .required(true)
    .multiple(true))]
pub(crate) struct Sources {
    /// Recordings to play, in this order
    #[arg(value_name = "FILE", value_parser = path())]
    pub(crate) files: Vec<PathBuf>,
    /// Play all .h5 and .hdf5 files of a directory
    #[arg(long, value_name = "DIR", value_parser = path())]
    pub(crate) directory: Option<PathBuf>,
    /// Include the directories below --directory
    #[arg(long, requires = "directory")]
    pub(crate) recursive: bool,
    /// Add recordings that are finished later in --directory
    #[arg(long, requires = "directory")]
    pub(crate) watch: bool,
}

/// How the player can be reached.
#[derive(Args)]
#[group(skip)]
pub(crate) struct Access {
    /// Port of the address, 0 for any free one
    #[arg(
        long,
        value_name = "PORT",
        default_value_t = 0,
        hide_default_value = true
    )]
    pub(crate) port: u16,
    /// Only print the address
    #[arg(long)]
    pub(crate) no_browser: bool,
}

pub(crate) fn run(arguments: &Arguments) -> ExitCode {
    let Arguments {
        sources,
        access,
        color,
    } = arguments;
    let Err(failure) = check(sources).and_then(|()| serve(sources, access));
    console::fail(&failure, false, color.color)
}

fn check(sources: &Sources) -> Result<(), Failure> {
    match sources.files.iter().find(|path| path.is_dir()) {
        None => Ok(()),
        Some(path) => {
            let path = path.display();
            let reason = format!("{path} is a directory, use --directory {path}");
            Err(Failure::new(Outcome::UsageError, "Error", reason))
        }
    }
}

/// Serves the recordings until the process is stopped from outside.
fn serve(_: &Sources, _: &Access) -> Result<Infallible, Failure> {
    let reason = "this version cannot play recordings yet";
    let label = env!("CARGO_BIN_NAME");
    Err(Failure::new(Outcome::PlaybackFailed, label, reason))
}
