//! The cameras that are connected to this computer.

use crate::{
    Cameras, Controls, DiscoveryError, FinishedSession, HardwareFindings, Inventory, RecordError,
    Searched, check::compare,
};
use cam_recorder_camera_protocol as protocol;
use cam_recorder_camera_supervisor::{
    CameraProgram, CleanUpEnd, DiscoverError, Limits, Output, Search, Supervisor,
};
use cam_recorder_config::LoadedSession;
use cam_recorder_events::{RecordStatus, error_text};
use cam_recorder_install::InstalledVersion;
use std::{
    env,
    path::{Path, PathBuf},
};

/// The first board of the driver. A camera program refuses to choose between two.
const BOARD: &str = "/dev/menable0";

/// Names the camera program for a recorder that was not installed.
const DEVELOPMENT_PROGRAM: &str = "CAM_RECORDER_CAMERA_PROGRAM";

const UNSAFE_OUTPUTS: &str = "Switch off what they control, solve the problem and run `cam-recorder \
                              list` until it no longer reports this";

pub(crate) fn unknown_outputs() -> String {
    format!(
        "nothing has checked the outputs of the frame grabber, so they may still be on. \
         Let any recording or search in progress finish first. {UNSAFE_OUTPUTS}"
    )
}

/// Cameras behind the camera program, which runs in processes of its own.
#[derive(Clone, Debug, Default)]
pub struct ConnectedCameras {
    /// `None` is what belongs to this recorder.
    chosen: Option<(CameraProgram, PathBuf)>,
}

impl ConnectedCameras {
    /// Uses the camera program that was installed together with this recorder.
    ///
    /// A recorder that was not installed, such as one from `cargo build`, uses the one that
    /// the variable `CAM_RECORDER_CAMERA_PROGRAM` names. An installed one ignores it.
    pub fn of_this_recorder() -> Self {
        Self::default()
    }

    /// For tests with another program and a file that stands for the board.
    pub fn with(program: CameraProgram, board: PathBuf) -> Self {
        Self {
            chosen: Some((program, board)),
        }
    }

    fn program(&self) -> Result<(CameraProgram, PathBuf), String> {
        let (mut program, board) = match &self.chosen {
            Some(chosen) => chosen.clone(),
            None => (own_program()?, BOARD.into()),
        };
        // Command searches PATH for a bare name. Resolve it in both
        // processes so the keeper verifies the image the recorder starts.
        if !program.path.as_os_str().as_encoded_bytes().contains(&b'/') {
            use rustix::fs::{Access, AtFlags, CWD, accessat};
            let path = program
                .environment
                .iter()
                .rev()
                .find(|(name, _)| name == "PATH")
                .map(|(_, value)| value.clone())
                .or_else(|| env::var_os("PATH"))
                .ok_or("cannot locate the camera program without PATH")?;
            program.path = env::split_paths(&path)
                .map(|directory| directory.join(&program.path))
                .find(|candidate| {
                    candidate.is_file()
                        && accessat(CWD, candidate, Access::EXEC_OK, AtFlags::EACCESS).is_ok()
                })
                .and_then(|candidate| std::path::absolute(candidate).ok())
                .ok_or("cannot find an executable camera program on PATH")?;
        }
        Ok((program, board))
    }

    /// Dispatch the private device holder before parsing recorder arguments.
    pub fn run(&mut self, arguments: &[std::ffi::OsString]) -> std::process::ExitCode {
        use cam_recorder_camera_supervisor::{KEEPER_ARGUMENT, keep_device};
        use std::process::ExitCode;
        if matches!(arguments, [arg] if arg == KEEPER_ARGUMENT) {
            cam_recorder_cli::keep_version_in_use();
            let Ok((program, board)) = self.program() else {
                return ExitCode::FAILURE;
            };
            return match keep_device(program, board) {
                Ok(()) => ExitCode::SUCCESS,
                Err(_) => ExitCode::FAILURE,
            };
        }
        crate::run(arguments, self)
    }

    /// Opens the board for camera processes. The error is for the operator.
    pub(crate) fn supervisor(&self) -> Result<Supervisor, String> {
        self.supervisor_for(false)
    }

    fn supervisor_for(&self, identities: bool) -> Result<Supervisor, String> {
        let (mut program, board) = self.program()?;
        if identities {
            // Only the discovery role acts on this argument. Any subsequent cleanup
            // still runs in full under the same supervisor and device keeper.
            program.arguments.push(protocol::IDENTITIES_ARGUMENT.into());
        }
        Supervisor::guarded(program, Path::new(&board), Limits::default())
            .map_err(|error| error_text(&error))
    }

    fn search(
        &self,
        camera_output: &mut String,
        verbose: bool,
        identities: bool,
    ) -> Searched<protocol::Inventory> {
        let mut supervisor = match self.supervisor_for(identities) {
            Ok(supervisor) => supervisor,
            Err(reason) => {
                return Searched {
                    found: Err(DiscoveryError::Failed(reason)),
                    display_only: None,
                    outputs: Some(unknown_outputs()),
                };
            }
        };
        Self::discover(&mut supervisor, camera_output, verbose)
    }

    pub(crate) fn discover(
        supervisor: &mut Supervisor,
        camera_output: &mut String,
        verbose: bool,
    ) -> Searched<protocol::Inventory> {
        // Each process has its own end time, even when cleanup takes
        // longer than the window for explaining a failed search.
        let mut append = |output: &Output| {
            if !camera_output.is_empty() && !camera_output.ends_with('\n') {
                camera_output.push('\n');
            }
            if verbose {
                camera_output.push_str(&output.text);
            } else {
                camera_output.push_str(&output.recent(None, false));
            }
        };
        let search = supervisor.discover();
        append(&search.output);
        let cleanup = supervisor.settle();
        if let Some(end) = cleanup {
            append(&end.output);
        }
        checked_search(search, cleanup)
    }
}

fn checked_search(search: Search, cleanup: Option<&CleanUpEnd>) -> Searched<protocol::Inventory> {
    let mut outputs = match cleanup {
        Some(end) => problem(end),
        None => (!search.board_was_opened).then(unknown_outputs),
    };
    let mut failures = Vec::new();
    let (inventory, release_failure_only) = match search.found {
        Ok(inventory) => (Some(inventory), false),
        Err(DiscoverError::Incomplete {
            inventory,
            reason,
            release_failure_only,
        }) => {
            failures.push(reason);
            (Some(*inventory), release_failure_only)
        }
        Err(error) => {
            failures.push(error.to_string());
            (None, false)
        }
    };
    if let Some(end) = cleanup
        && !end.is_complete()
    {
        if let Ok(report) = &end.report
            && let Err(error) = &report.released
        {
            failures.push(format!(
                "could not release the board during cleanup: {error}"
            ));
        }
        failures.extend(end.exit_error.iter().cloned());
    }
    let (found, display_only) = match (inventory, &mut outputs) {
        (Some(inventory), _) if failures.is_empty() => (Ok(inventory), None),
        // A timely search can report a problem with the outputs. A crash
        // or timeout must remain a failed search even with this warning.
        (Some(inventory), Some(warning)) if release_failure_only => {
            warning.push_str(&format!("; {}", failures.join("; ")));
            (Ok(inventory), None)
        }
        (inventory, _) => (Err(DiscoveryError::Failed(failures.join("; "))), inventory),
    };
    Searched {
        found,
        display_only,
        outputs,
    }
}

#[test]
fn discovery_rejects_failed_cleanup_even_with_both_outputs_low() {
    let inventory = protocol::Inventory {
        board: protocol::BoardFacts {
            serial: "synthetic".into(),
            model: "board".into(),
            applet: "applet".into(),
            sdk_version: "test".into(),
        },
        connection: None,
        front_reference_high: Ok(true),
        cameras: Vec::new(),
    };
    let search = |found| Search {
        found,
        board_was_opened: true,
        output: Default::default(),
    };
    let mut end = CleanUpEnd {
        launch: None,
        report: Ok(protocol::ReleaseReport {
            triggers_stopped: Ok(()),
            acknowledgement_low: Ok(()),
            released: Ok(()),
        }),
        exit_error: Some("cleanup timed out".into()),
        output: Default::default(),
    };
    let result = checked_search(search(Ok(inventory.clone())), Some(&end));
    assert!(result.outputs.is_none());
    assert_eq!(
        result.found,
        Err(DiscoveryError::Failed("cleanup timed out".into()))
    );

    end.exit_error = None;
    end.report.as_mut().unwrap().released = Err(protocol::CameraError::failed("still held"));
    let result = checked_search(search(Ok(inventory.clone())), Some(&end));
    assert!(result.outputs.is_none());
    assert!(
        matches!(result.found, Err(DiscoveryError::Failed(reason)) if reason.contains("still held"))
    );

    // A later successful cleanup cannot cure an earlier failed search.
    end.report.as_mut().unwrap().released = Ok(());
    let partial = DiscoverError::Incomplete {
        inventory: Box::new(inventory.clone()),
        reason: "release failed".into(),
        release_failure_only: true,
    };
    let result = checked_search(search(Err(partial)), Some(&end));
    assert!(result.outputs.is_none());
    assert_eq!(result.display_only, Some(inventory));
    assert_eq!(
        result.found,
        Err(DiscoveryError::Failed("release failed".into()))
    );
}

/// The camera program that belongs to this recorder.
fn own_program() -> Result<CameraProgram, String> {
    let installed = InstalledVersion::of_this_program().map_err(|error| error_text(&error))?;
    let path = match installed {
        Some(version) => installed_camera_program(&version)?,
        None => env::var_os(DEVELOPMENT_PROGRAM)
            .map(PathBuf::from)
            .ok_or_else(|| {
                format!(
                    "this recorder was not installed, so it has no camera program. Install \
                     cam-recorder with --cameras, or name a camera program for development with \
                     {DEVELOPMENT_PROGRAM}"
                )
            })?,
    };
    Ok(CameraProgram {
        path,
        ..CameraProgram::default()
    })
}

fn installed_camera_program(version: &InstalledVersion) -> Result<PathBuf, String> {
    let problem = match version.camera_program() {
        Ok(Some((path, _))) => return Ok(path),
        Ok(None) => "this version was installed without the camera program".to_owned(),
        Err(error) => error_text(&error),
    };
    let recorder = version.recorder_command();
    Err(format!(
        "{problem}. Run `{recorder} self update --cameras` to build the camera program"
    ))
}

/// Which outputs a cleanup could not make safe.
pub(crate) fn problem(end: &CleanUpEnd) -> Option<String> {
    let problem = match &end.report {
        Ok(report) => {
            let outputs = [
                (&report.triggers_stopped, "the Frame Trigger (Front GPO0)"),
                (
                    &report.acknowledgement_low,
                    "the acknowledgement (Front GPO1)",
                ),
            ];
            let problems = outputs.into_iter().filter_map(|(state, output)| {
                let error = state.as_ref().err()?;
                Some(format!("{output} may still be on: {error}"))
            });
            let problems: Vec<_> = problems.collect();
            if problems.is_empty() {
                return None;
            }
            problems.join("; ")
        }
        Err(reason) => format!("the outputs of the frame grabber may still be on: {reason}"),
    };
    Some(format!("{problem}. {UNSAFE_OUTPUTS}"))
}

impl Cameras for ConnectedCameras {
    fn inventory(&mut self, camera_output: &mut String, verbose: bool) -> Searched<Inventory> {
        self.search(camera_output, verbose, false).map(|inventory| {
            for camera in &inventory.cameras {
                if let Err(error) = &camera.state {
                    camera_output.push_str(&format!("\n{}: {error}", camera.serial));
                }
            }
            Inventory::from(inventory)
        })
    }

    fn identities(&mut self, camera_output: &mut String) -> Searched<Inventory> {
        self.search(camera_output, false, true).map(Inventory::from)
    }

    fn compare(
        &mut self,
        session: &LoadedSession,
        camera_output: &mut String,
        verbose: bool,
    ) -> Searched<HardwareFindings> {
        self.search(camera_output, verbose, false)
            .map(|found| compare(session.session.settings(), &found))
    }

    fn record(
        &mut self,
        session: LoadedSession,
        controls: Controls<'_>,
        status: &mut RecordStatus,
    ) -> Result<FinishedSession, RecordError> {
        crate::record::connected(self, session, controls, status)
    }
}
