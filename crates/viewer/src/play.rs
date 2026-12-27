//! Playing recordings in the browser.

use crate::browser;
use cam_recorder_cli::{ColorArgument, console, path};
use cam_recorder_events::{Failure, Outcome};
use cam_recorder_playback::{self as playback, Collection, Directory, Player, page};
use cam_recorder_web::{Response, Server};
use clap::{ArgGroup, Args};
#[cfg(unix)]
use std::io;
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
fn serve(sources: &Sources, access: &Access) -> Result<Infallible, Failure> {
    end_when_stopped().map_err(|error| failed(format!("cannot listen for signals: {error}")))?;
    let directory = sources.directory.clone().map(|path| Directory {
        path,
        recursive: sources.recursive,
    });
    let collection = Collection::open(playback::Sources {
        files: sources.files.clone(),
        directory,
        watch: sources.watch,
    });
    let player = Player::new(collection.map_err(failed)?);
    let port = access.port;
    let server = Server::bind(port)
        .map_err(|error| failed(format!("cannot listen on port {port}: {error}")))?;
    let url = server.url();
    // Whoever started this may have closed the output, but can still use it.
    let _ = console::report(Outcome::Ok, &format!("{url}\n"));
    if !access.no_browser {
        browser::open(&url);
    }
    server.serve(move |request| {
        if request.path == "/" {
            return page(request);
        }
        let answer = player.answer(request);
        answer.unwrap_or_else(|| Response::error(404, "not found"))
    })
}

fn failed(reason: String) -> Failure {
    Failure::new(Outcome::PlaybackFailed, env!("CARGO_BIN_NAME"), reason)
}

/// Nothing has to be finished or saved, so the process can just end.
#[cfg(unix)]
fn end_when_stopped() -> io::Result<()> {
    extern "C" fn end(_: libc::c_int) {
        // SAFETY: this call is allowed at any point of the program. It runs nothing else.
        unsafe { libc::_exit(0) }
    }
    let handler = end as extern "C" fn(libc::c_int) as libc::sighandler_t;
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        if signal == libc::SIGHUP && ignores_hangup() {
            continue;
        }
        // SAFETY: the handler has the expected form and stays valid.
        if unsafe { libc::signal(signal, handler) } == libc::SIG_ERR {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Nothing has to be finished or saved, so the process can just end.
#[cfg(windows)]
fn end_when_stopped() -> Result<(), ctrlc::Error> {
    ctrlc::set_handler(|| std::process::exit(0))
}

/// Whether the process was started with `nohup` or in a similar way.
#[cfg(unix)]
fn ignores_hangup() -> bool {
    // SAFETY: all zeros is a valid value of this C structure.
    let mut current: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: without a new action, the call only writes to `current`.
    let failed = unsafe { libc::sigaction(libc::SIGHUP, std::ptr::null(), &mut current) } != 0;
    !failed && current.sa_sigaction == libc::SIG_IGN
}
