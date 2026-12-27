use crate::{
    browser,
    outcome::{Failure, Outcome, deliver_failure, deliver_report},
};
use cam_recorder_playback::{Collection, Directory, Player, Sources, page};
use cam_recorder_web::{Response, Server};
use clap::Args;
use std::{io::Write, path::PathBuf, process::ExitCode};

#[derive(Args)]
pub(crate) struct Arguments {
    /// Recordings to play, in this order
    #[arg(value_name = "FILE")]
    files: Vec<PathBuf>,
    /// Play all .h5 and .hdf5 files of a directory
    #[arg(long, value_name = "DIR")]
    directory: Option<PathBuf>,
    /// Include the directories below
    #[arg(long, requires = "directory")]
    recursive: bool,
    /// Add recordings that are finished later
    #[arg(long, requires = "directory")]
    watch: bool,
    /// Port of the address, 0 for any free one
    #[arg(long, value_name = "PORT")]
    port: Option<u16>,
    /// Only print the address
    #[arg(long)]
    no_browser: bool,
}

impl Arguments {
    pub(crate) fn is_empty(&self) -> bool {
        self.files.is_empty() && self.directory.is_none() && self.port.is_none() && !self.no_browser
    }
}

/// Serves the recordings until the process is stopped from outside.
pub(crate) fn run(
    arguments: Arguments,
    output: &mut impl Write,
    errors: &mut impl Write,
) -> ExitCode {
    let opens_browser = !arguments.no_browser;
    let (server, player) = match prepare(arguments) {
        Ok(prepared) => prepared,
        Err(failure) => return deliver_failure(&failure, false, output, errors),
    };
    let url = server.url();
    // Whoever started this may have closed the output, but can still use it.
    let _ = deliver_report(Outcome::Ok, format!("{url}\n").as_bytes(), output, errors);
    if opens_browser {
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

fn prepare(arguments: Arguments) -> Result<(Server, Player), Failure> {
    let usage = |message: String| Failure {
        outcome: Outcome::UsageError,
        message,
    };
    let failed = |message: String| Failure {
        outcome: Outcome::PlaybackFailed,
        message,
    };
    if arguments.files.is_empty() && arguments.directory.is_none() {
        return Err(usage("name a recording or use --directory".into()));
    }
    if let Some(path) = arguments.files.iter().find(|path| path.is_dir()) {
        let path = path.display();
        return Err(usage(format!(
            "{path} is a directory, use --directory {path}"
        )));
    }
    end_when_stopped().map_err(|error| failed(format!("cannot listen for signals: {error}")))?;
    let recursive = arguments.recursive;
    let collection = Collection::open(Sources {
        files: arguments.files,
        directory: arguments
            .directory
            .map(|path| Directory { path, recursive }),
        watch: arguments.watch,
    });
    let collection = collection.map_err(failed)?;
    let port = arguments.port.unwrap_or(0);
    let server = Server::bind(port)
        .map_err(|error| failed(format!("cannot listen on port {port}: {error}")))?;
    Ok((server, Player::new(collection)))
}

/// Nothing has to be finished or saved, so the process can just end.
fn end_when_stopped() -> Result<(), ctrlc::Error> {
    #[cfg(unix)]
    let outlives_terminal = ignores_hangup();
    ctrlc::set_handler(|| std::process::exit(0))?;
    #[cfg(unix)]
    if outlives_terminal {
        // SAFETY: no code of this process runs for an ignored signal.
        unsafe { libc::signal(libc::SIGHUP, libc::SIG_IGN) };
    }
    Ok(())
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
