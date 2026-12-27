//! The cameras that are connected to this computer.

use crate::{
    Cameras, Controls, DiscoveryError, FinishedSession, HardwareFindings, Inventory, RecordError,
    Searched, check::compare,
};
use cam_recorder_camera_protocol as protocol;
use cam_recorder_camera_supervisor::{CameraProgram, CleanUpEnd, Limits, Supervisor};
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
            use std::os::unix::fs::PermissionsExt;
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
                    candidate
                        .metadata()
                        .is_ok_and(|file| file.is_file() && file.permissions().mode() & 0o111 != 0)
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
        let (program, board) = self.program()?;
        Supervisor::guarded(program, Path::new(&board), Limits::default())
            .map_err(|error| error_text(&error))
    }

    fn search(&self, camera_output: &mut String) -> Searched<protocol::Inventory> {
        let mut supervisor = match self.supervisor() {
            Ok(supervisor) => supervisor,
            Err(reason) => {
                return Searched {
                    found: Err(DiscoveryError::Failed(reason)),
                    outputs: Some(unknown_outputs()),
                };
            }
        };
        Self::discover(&mut supervisor, camera_output)
    }

    pub(crate) fn discover(
        supervisor: &mut Supervisor,
        camera_output: &mut String,
    ) -> Searched<protocol::Inventory> {
        let search = supervisor.discover();
        camera_output.push_str(&search.output.text);
        let outputs = match supervisor.settle() {
            Some(end) => {
                camera_output.push('\n');
                camera_output.push_str(&end.output.text);
                problem(end)
            }
            None => (!search.board_was_opened).then(unknown_outputs),
        };
        Searched {
            found: search
                .found
                .map_err(|error| DiscoveryError::Failed(error.to_string())),
            outputs,
        }
    }
}

/// The camera program that belongs to this recorder.
fn own_program() -> Result<CameraProgram, String> {
    let installed = InstalledVersion::of_this_program().map_err(|error| error_text(&error))?;
    let path = match installed {
        Some(version) => match version.camera_program() {
            Ok(Some((path, _))) => path,
            Ok(None) => {
                return Err(
                    "this version was installed without the camera program. Run \
                            `cam-recorder self update --cameras` to build it"
                        .into(),
                );
            }
            Err(error) => {
                return Err(format!(
                    "{}. Run `cam-recorder self update --cameras` to build it again",
                    error_text(&error)
                ));
            }
        },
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
    fn inventory(&mut self, camera_output: &mut String) -> Searched<Inventory> {
        let searched = self.search(camera_output);
        for camera in searched.found.iter().flat_map(|found| &found.cameras) {
            if let Err(error) = &camera.state {
                camera_output.push_str(&format!("\n{}: {error}", camera.serial));
            }
        }
        searched.map(Inventory::from)
    }

    fn compare(
        &mut self,
        session: &LoadedSession,
        camera_output: &mut String,
    ) -> Searched<HardwareFindings> {
        self.search(camera_output)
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
