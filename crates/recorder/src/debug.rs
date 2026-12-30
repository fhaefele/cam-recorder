//! Offline simulations use the recording pipeline with a private simulator
//! process and an anonymous regular file standing in for its board.

mod config;
mod inputs;
mod report;
mod schedule;

pub(crate) use schedule::Schedule;

use crate::{Controls, record};
use cam_recorder_budget::{Available, Budget, ThisMachine};
use cam_recorder_camera_protocol::Role;
use cam_recorder_camera_simulation::{inspect_sources, run_debug};
use cam_recorder_camera_supervisor::{CameraProgram, Limits, Supervisor};
use cam_recorder_cli::{console, path};
use cam_recorder_config::LoadedSession;
use cam_recorder_events::{ColorChoice, Failure, Outcome, RecordStatus, StatusStream};
use cam_recorder_model::PixelFormat;
use cam_recorder_requests::{Input, Step, StopSignals};
use clap::{Args, Subcommand};
use rustix::fs::{MemfdFlags, memfd_create};
use serde_json::json;
use std::{
    ffi::OsString,
    num::NonZeroU64,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::mpsc::Receiver,
    time::{Duration, Instant},
};

pub(crate) const HELPER: &str = "--simulate-cameras";

/// Only the simulator can serve this private invocation. The supervisor
/// appends the role after the ordered pairs of source paths and identities.
pub(crate) fn helper(args: &[OsString]) -> ExitCode {
    let [count, clips @ .., role] = args else {
        return ExitCode::FAILURE;
    };
    let Some(count @ 1..=4) = count.to_str().and_then(|n| n.parse::<u8>().ok()) else {
        return ExitCode::FAILURE;
    };
    if role.to_str().and_then(Role::from_argument).is_none() {
        return ExitCode::FAILURE;
    }
    let (pairs, rest) = clips.as_chunks::<2>();
    if !rest.is_empty() || pairs.len() > cam_recorder_camera_simulation::MAX_SOURCES {
        return ExitCode::FAILURE;
    }
    let mut files = Vec::with_capacity(pairs.len());
    for [path, id] in pairs {
        let Some(id) = id.to_str() else {
            return ExitCode::FAILURE;
        };
        files.push((PathBuf::from(path), id.to_owned()));
    }
    run_debug(count, files)
}

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Record offline with simulated cameras and report the results
    ///
    /// Requests run in real time from the first armed state. The default is
    /// one request at zero. Capture continues until all writers finish.
    /// The session uses simulated IDs and new timestamps. Stored pixels loop
    /// in file order starting with the first pulse, including prehistory.
    /// Large inputs use a centered sample from each clip, shown in the report.
    /// Preview follows the configuration, with live editing disabled.
    /// The simulation stops after 65 minutes and drains accepted recordings.
    Simulate(Arguments),
}

#[derive(Args)]
pub(crate) struct Arguments {
    /// Read effective-session.toml, runtime.jsonl and recordings from a run
    #[arg(long, value_name = "DIR", value_parser = path())]
    session: Option<PathBuf>,
    /// Session TOML to use instead of the one in --session
    #[arg(long, required_unless_present = "session", value_name = "PATH", value_parser = path())]
    config: Option<PathBuf>,
    /// Create a new private directory here, ignoring the configured destination
    #[arg(long, value_name = "NEW_DIR", value_parser = path())]
    output: PathBuf,
    /// Use pixels from this recording. Repeat for more. Without recordings, generate pixels
    #[arg(long = "source", value_name = "CLIP.h5", value_parser = path())]
    sources: Vec<PathBuf>,
    /// Replay the intervals between requests from this runtime log
    #[arg(long, value_name = "LOG", value_parser = path())]
    runtime: Option<PathBuf>,
    /// Request offsets in milliseconds, for example 0,3500,7000
    #[arg(long, conflicts_with = "runtime", value_name = "OFFSETS")]
    triggers_ms: Option<String>,
    /// Override the configured number of recording writers
    #[arg(long, value_name = "N")]
    writers: Option<NonZeroU64>,
    /// Override the number of recording slots
    #[arg(long, value_name = "N")]
    capacity: Option<NonZeroU64>,
    /// Print one JSON report
    #[arg(long)]
    json: bool,
}

fn failed(reason: impl std::fmt::Display) -> Failure {
    Failure::new(Outcome::RecordingFailed, "Simulation failed", reason)
}

fn invalid(reason: impl std::fmt::Display) -> Failure {
    crate::session::invalid(reason, None)
}

impl Command {
    pub(crate) fn run(self) -> ExitCode {
        let Self::Simulate(args) = self;
        let json = args.json;
        match start(args) {
            Ok((outcome, text)) => console::report(outcome, &text),
            Err(error) => console::fail(&error, json, ColorChoice::Never),
        }
    }
}

fn start(args: Arguments) -> Result<(Outcome, String), Failure> {
    let (signals, inputs) = StopSignals::install().map_err(failed)?;
    let deadline = Instant::now() + Duration::from_secs(65 * 60);
    let json = args.json;
    let prepared = interruptible(&signals, deadline, "simulation-input", move || {
        prepare(&args)
    })?;
    simulate(prepared, &signals, inputs, deadline, json)
}

const TIMEOUT: &str = "simulation exceeded the 65 minute time limit";

fn interrupted() -> Failure {
    Failure::new(
        Outcome::Interrupted,
        "Simulation interrupted",
        "stop requested",
    )
}

fn check(signals: &StopSignals, deadline: Instant) -> Result<(), Failure> {
    if signals.is_stopping() {
        return Err(interrupted());
    }
    if Instant::now() >= deadline {
        return Err(failed(TIMEOUT));
    }
    Ok(())
}

// Only for work that can be left behind. Never give these threads a way to
// launch the camera process or start a recording after the caller has stopped.
fn interruptible<T: Send + 'static>(
    signals: &StopSignals,
    deadline: Instant,
    name: &str,
    work: impl FnOnce() -> Result<T, Failure> + Send + 'static,
) -> Result<T, Failure> {
    check(signals, deadline)?;
    let step = Step::start(name, work).map_err(failed)?;
    let bounded = Step::start("simulation-deadline", move || {
        step.within(deadline.saturating_duration_since(Instant::now()))
    })
    .map_err(failed)?;
    let result = bounded.unless_stopped(signals).map_err(|_| interrupted())?;
    check(signals, deadline)?;
    result.ok_or_else(|| failed(TIMEOUT))?
}

struct Prepared {
    loaded: LoadedSession,
    offsets: Vec<Duration>,
    description: String,
    input: serde_json::Value,
    arguments: Vec<OsString>,
}

fn prepare(args: &Arguments) -> Result<Prepared, Failure> {
    let paths = inputs::resolve(
        args.session.as_deref(),
        args.config.as_deref(),
        &args.sources,
        args.runtime.as_deref(),
        args.triggers_ms.is_some(),
    )
    .map_err(invalid)?;
    let offsets =
        report::schedule(paths.runtime.as_deref(), args.triggers_ms.as_deref()).map_err(invalid)?;
    let loaded = config::prepare(&paths.config, args).map_err(invalid)?;
    if let Some(error) = crate::session::broken_timing(&loaded) {
        return Err(error);
    }
    let settings = loaded.session.settings();
    let count = settings.cameras.len();
    let sources = inspect_sources(&paths.sources).map_err(invalid)?;
    if let Some(first) = sources.first()
        && (count != usize::from(first.cameras)
            || settings.pixel_format != PixelFormat::Mono8
            || settings.cameras.values().any(|camera| {
                let roi = camera.settings.readout_region;
                roi.width() != first.width as u64 || roi.height() != first.height as u64
            }))
    {
        return Err(invalid(
            "source camera count, Mono8 pixel format and image dimensions must match the configuration",
        ));
    }
    let bytes = sources.iter().map(|clip| clip.bytes).sum::<u64>();
    if bytes != 0 {
        let budget =
            Budget::new(settings, &crate::check::requested_buffers(settings)).map_err(invalid)?;
        let memory = Available::measure_memory(&ThisMachine).map_err(failed)?;
        if let Some(shortage) = budget.memory_shortage(memory.saturating_sub(bytes)) {
            return Err(Failure::new(
                Outcome::ResourcesUnavailable,
                "Insufficient memory for simulation",
                shortage,
            ));
        }
    }
    let frames = sources.iter().map(|clip| clip.frames).sum::<usize>();
    let selected = sources.iter().map(|clip| clip.selected).sum::<usize>();
    let selection: Vec<_> = sources
        .iter()
        .map(|clip| {
            json!({
                "start": clip.start, "selected": clip.selected, "frames": clip.frames
            })
        })
        .collect();
    let recording = &settings.recording;
    let input = json!({
        "source": if sources.is_empty() { "synthetic" } else { "recordings" },
        "clips": sources.len(),
        "frames_per_loop": selected,
        "frames_available": frames,
        "sampled": frames != selected,
        "selection": selection,
        "source_bytes": bytes,
        "source_frame_rate_hz": sources.first().map(|clip| clip.fps),
        "cameras": count,
        "frame_rate_hz": settings.hardware.frame_rate_hz,
        "pre_trigger_frames": recording.window.pre_trigger_frames(),
        "post_trigger_frames": recording.window.post_trigger_frames(),
        "requests": offsets.len(),
        "writer_workers": recording.writer_workers,
        "recording_capacity": recording.recording_capacity,
        "preview": settings.preview.enabled,
    });
    let pixels = if sources.is_empty() {
        "generated pixels".to_owned()
    } else {
        format!("{selected} of {frames} source groups looping from the first pulse")
    };
    let description = format!(
        "Offline simulation with synthetic cameras and timestamps, {pixels}. Scheduled requests use the keyboard route."
    );
    let mut arguments = vec![HELPER.into(), count.to_string().into()];
    for (path, clip) in paths.sources.into_iter().zip(sources) {
        arguments.push(path.into_os_string());
        arguments.push(clip.id.into());
    }
    Ok(Prepared {
        loaded,
        offsets,
        description,
        input,
        arguments,
    })
}

fn simulate(
    prepared: Prepared,
    signals: &StopSignals,
    inputs: Receiver<Input>,
    deadline: Instant,
    json: bool,
) -> Result<(Outcome, String), Failure> {
    let Prepared {
        loaded,
        offsets,
        description,
        input,
        arguments,
    } = prepared;
    // Never use installed camera program lookup, environment overrides or
    // the real device. Keep the memfd live for the supervisor's path checks.
    let board = memfd_create("simulation", MemfdFlags::CLOEXEC).map_err(failed)?;
    let device = format!("/proc/self/fd/{}", board.as_raw_fd());
    let supervisor = Supervisor::new(
        CameraProgram {
            path: "/proc/self/exe".into(),
            arguments,
            environment: Vec::new(),
        },
        Path::new(&device),
        Limits {
            open: Duration::from_secs(120),
            ..Limits::default()
        },
    )
    .map_err(failed)?;
    let stopping = signals.clone();
    let loaded = interruptible(signals, deadline, "simulation-output", move || {
        check(&stopping, deadline)?;
        config::create_output(&loaded).map_err(|error| {
            invalid(format!(
                "cannot create new output directory {}: {error}",
                loaded.session.directory().display()
            ))
        })?;
        Ok(loaded)
    })?;
    let (schedule, inputs) =
        Schedule::new(description, offsets, inputs, deadline).map_err(failed)?;
    let controls = Controls { signals, inputs };
    let mut status = RecordStatus::json(StatusStream::disabled(), StatusStream::disabled());
    // From launch through drain, the session itself must handle a stop.
    check(signals, deadline)?;
    let finished =
        record::with_supervisor(supervisor, loaded, controls, &mut status, Some(schedule))?;
    let outcome = status.finished(finished.run_directory.as_deref(), &finished.recordings);
    status.close();
    check(signals, deadline)?;
    let directory = finished
        .run_directory
        .ok_or_else(|| failed("simulation ended before any requests"))?;
    let (text, valid) = interruptible(signals, deadline, "simulation-report", move || {
        report::report(Path::new(&directory), json, &input).map_err(failed)
    })?;
    Ok((
        if valid {
            outcome
        } else {
            Outcome::CaptureInvalid
        },
        text,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::process::{Signal, getpid, kill_process};
    use std::{env, sync::mpsc};

    #[test]
    fn a_stop_interrupts_held_input_preparation() {
        // The signal handlers belong to the whole process. Isolate them
        // from the tests of the recorder's other commands.
        const CHILD: &str = "TEST_SIMULATION_INTERRUPTION";
        if env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(env::current_exe().unwrap())
                .args([
                    "--exact",
                    "debug::tests::a_stop_interrupts_held_input_preparation",
                ])
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert!(status.success(), "{status}");
            return;
        }

        for signal in [Signal::INT, Signal::TERM] {
            let (signals, _inputs) = StopSignals::install().unwrap();
            let (release, held) = mpsc::channel();
            let deadline = Instant::now() + Duration::from_secs(30);
            let result = interruptible(&signals, deadline, "held-input", move || {
                kill_process(getpid(), signal).unwrap();
                let _ = held.recv_timeout(Duration::from_secs(10));
                Ok(())
            });
            assert_eq!(result.unwrap_err().outcome, Outcome::Interrupted);
            // The input worker must still be waiting when we return.
            release.send(()).unwrap();
        }
    }
}
