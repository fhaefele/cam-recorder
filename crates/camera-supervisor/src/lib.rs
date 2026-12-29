//! The recorder's side of the camera process.
//!
//! A [`Supervisor`] starts the camera program, one process at a time. The
//! [`CameraProcess`] takes requests, returns everything that arrives as an
//! [`Event`], and limits every wait with the clock of the recorder. Whatever the
//! process does, its [`End`] has the groups that it finished and the image pool.
//!
//! For a real board, the executable must handle [`KEEPER_ARGUMENT`] before
//! parsing operator options. Call [`keep_device`] with the same camera program
//! and device path, then exit with its result. The supervisor starts this
//! copy of the executable to hold the device lock across a camera crash.
//!
//! ```no_run
//! # use std::{path::Path, time::{Duration, Instant}};
//! # use cam_recorder_camera_protocol::{OpenRequest, StartCapture};
//! # use cam_recorder_camera_supervisor::{CameraProgram, Event, Limits, Supervisor};
//! # use cam_recorder_images::ImagePool;
//! # fn record(request: OpenRequest, pool: ImagePool, capture: StartCapture)
//! # -> Result<(), Box<dyn std::error::Error>> {
//! let program = CameraProgram { path: "/usr/libexec/cameras".into(), ..Default::default() };
//! let mut supervisor = Supervisor::new(program, Path::new("/dev/board"), Limits::default())?;
//! let mut cameras = supervisor.start()?;
//! cameras.open(request)?;
//! // After Event::Opened, with a pool for the applied settings:
//! cameras.hand_over(pool)?;
//! cameras.start_capture(capture)?;
//! while let Ok(event) = cameras.next(Instant::now() + Duration::from_millis(100)) {
//!     if let Some(Event::Group(group)) = event {
//!         // Dropping the last lease of the images lets the slot be filled again.
//!         drop(group.images);
//!     }
//! }
//! let end = cameras.finish();
//! println!("{}", end.exit);
//! # Ok(())
//! # }
//! ```
//!
//! # End of a process
//!
//! [`CameraProcess::finish`] asks the process to close and kills it if it does not
//! do so in time. After a [`Failure`] it kills at once, because a process that
//! did not answer has little to say and the board generates pulses until somebody
//! stops them. The order is always the same:
//!
//! 1. Wait for the end of the process.
//! 2. Accept the groups that it had sent.
//! 3. Take back the slots that it had.
//! 4. If the state of the outputs is unknown, start a cleanup process.
//!
//! A process that contradicts itself or breaks the rules is not believed. The outputs are
//! unknown then, whatever it says about them.
//!
//! The next process starts only after the cleanup has ended. It gets a new pair of
//! sockets, so it cannot read anything that was meant for the previous one.
//!
//! # Looking for cameras
//!
//! [`Supervisor::discover`] uses a process of its own that ends by itself. It needs no
//! session and writes no setting of a camera. Opening the board stops its pulses, sets its
//! outputs to ground and resets its trigger settings.
//!
//! # The device file
//!
//! If the last process that has the device file of a frame grabber open dies during
//! a transfer, the driver can free memory that the board still writes to. The
//! supervisor therefore has the file open for its whole life, and after an unclear
//! end for some time longer. For a real device a second process must also
//! hold the same file before any camera program can run. It survives the
//! recorder, waits for actual camera process exit and attempts cleanup if
//! the recorder did not confirm a safe release. A process that never exits
//! keeps the lock. Killing all holders together cannot be made safe here.
//!
//! The driver lets any number of programs open the board, and each opening stops the pulses
//! of the others. So the supervisor locks the file, and its processes share the lock. It
//! ends with the last of them, also after the recorder was killed. The recorder that was
//! written in Python and the tools of the vendor do not know this lock. The driver tells
//! that one of them has the board, and then the supervisor does not open it either. They
//! can still open it later.

mod child;
mod clean_up;
mod connection;
mod expectations;
mod inbox;
mod keeper;
mod output;
mod process;
mod pulses;
mod users;

use std::{
    error::Error,
    fmt,
    fs::{File, TryLockError},
    io, mem,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use cam_recorder_camera_protocol::{
    CameraError, Discovery, ExitReason, FromCameras, Inventory, Role, WrongHello,
};
use cam_recorder_images::phases;

use crate::{
    child::{Child, GreetError, Stuck},
    clean_up::CleanUp,
    keeper::Keeper,
};

pub use child::{CameraProgram, Exit};
pub use clean_up::CleanUpEnd;
#[doc(hidden)]
pub use keeper::{ARGUMENT as KEEPER_ARGUMENT, serve as keep_device};
pub use output::Output;
pub use process::{
    CameraProcess, End, Event, Failure, Group, HandOverRefused, LaunchId, Operation, Outputs,
    RequestError,
};

/// How long the board may write after its process was killed.
const BOARD_SETTLES: Duration = Duration::from_secs(1);

/// The system ends a program with this code if it does not find a library of it.
const LIBRARY_MISSING: i32 = 127;

/// How long the recorder waits for each step, by its own clock. A step begins when it is
/// asked for and those before it are done. If its time is over, whatever has arrived until
/// half a second later still counts.
#[derive(Clone, Debug)]
pub struct Limits {
    /// From the start of the program to its version.
    pub hello: Duration,
    /// For each survey or open, including the front output bank check.
    pub open: Duration,
    /// Taking or returning the image pool separately from closing the cameras.
    pub pool: Duration,
    pub start: Duration,
    /// For each camera of the pool, in addition to `start`.
    pub start_camera: Duration,
    /// Between two groups while pulses come, in addition to the time after which the
    /// process itself reports that the images do not come.
    pub group: Duration,
    /// In addition to the limit in the request.
    pub stop: Duration,
    /// In addition to the length of a pulse.
    pub acknowledgement: Duration,
    /// After earlier requests finish. If an unused pool is returned as part
    /// of terminal shutdown, that return shares this same close deadline.
    pub close: Duration,
    /// From the last message or the closed connection to the end of the process.
    pub exit: Duration,
    /// From killing a process to its end.
    pub kill: Duration,
    /// How long one message may wait for a process that does not read.
    pub send: Duration,
    pub clean_up: Duration,
    /// For a standalone search, without the exchange of the versions.
    pub discover: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            hello: Duration::from_secs(5),
            open: Duration::from_secs(30),
            pool: Duration::from_secs(10),
            start: Duration::from_secs(5),
            // The first start after opening took 1.2 s for each camera.
            start_camera: Duration::from_secs(2),
            group: Duration::from_secs(2),
            stop: Duration::from_secs(5),
            acknowledgement: Duration::from_secs(1),
            close: Duration::from_secs(5),
            exit: Duration::from_secs(3),
            kill: Duration::from_secs(5),
            send: Duration::from_millis(500),
            clean_up: Duration::from_secs(15),
            discover: Duration::from_secs(15),
        }
    }
}

/// Starts camera processes, one after the other.
///
/// Dropping it waits for a cleanup that still runs. If a process outlasts
/// even the wait after killing it, a worker keeps the lock and attempts
/// cleanup when the process ends, for as long as the recorder lives.
#[derive(Debug)]
pub struct Supervisor {
    program: CameraProgram,
    limits: Limits,
    /// Open and locked.
    device: Arc<File>,
    keeper: Option<Arc<Keeper>>,
    /// Authorizing the next helper replaces the watched process. If the
    /// helper never uses the board, the earlier obligation still applies.
    cleanup_before_launch: bool,
    device_path: PathBuf,
    clean_up: Option<CleanUp>,
    /// Of the last process that used the board, if one was necessary.
    last_clean_up: Option<CleanUpEnd>,
    /// A process still starting or ending after its deadline.
    stuck: Option<Stuck>,
    /// A cleanup has yet to confirm release of the board.
    needs_cleanup: bool,
    /// Even a successful cleanup cannot shorten the delay after an
    /// uncertain stop. The recorder must not unlock before then.
    unlock_after: Instant,
}

/// After an unbounded wait, another program that ignores our lock may own
/// the board. Even opening it for cleanup would stop that program's pulses.
fn check_access(device: &Arc<File>, path: &Path) -> Result<(), DeviceError> {
    let failed = |problem| DeviceError {
        path: path.to_owned(),
        problem,
    };
    let free = users::recheck(Arc::clone(device), path.to_owned())
        .map_err(|error| failed(DeviceProblem::Check(error)))?;
    if !free {
        return Err(failed(DeviceProblem::Shared("another program".into())));
    }
    Ok(())
}

impl Supervisor {
    /// Opens the device file of the board and keeps it open and locked. Fails if another
    /// supervisor or one of its processes has it, or any other program.
    pub fn new(program: CameraProgram, device: &Path, limits: Limits) -> Result<Self, DeviceError> {
        Self::open(program, device, limits, false)
    }

    /// The recorder uses the same independent holder for simulated devices.
    /// Its entry point must dispatch [`KEEPER_ARGUMENT`] to [`keep_device`].
    pub fn guarded(
        program: CameraProgram,
        device: &Path,
        limits: Limits,
    ) -> Result<Self, DeviceError> {
        Self::open(program, device, limits, true)
    }

    fn open(
        program: CameraProgram,
        device: &Path,
        limits: Limits,
        guarded: bool,
    ) -> Result<Self, DeviceError> {
        let failed = |problem| DeviceError {
            path: device.to_owned(),
            problem,
        };
        phases::init();
        let file = File::options().read(true).write(true).open(device);
        let file = file.map_err(|error| failed(DeviceProblem::Open(error)))?;
        file.try_lock().map_err(|error| {
            failed(match error {
                TryLockError::WouldBlock => DeviceProblem::InUse,
                TryLockError::Error(error) => DeviceProblem::Lock(error),
            })
        })?;
        let file = Arc::new(file);
        if let Some(program) = users::initial(Arc::clone(&file), device.to_owned())
            .map_err(|error| failed(DeviceProblem::Check(error)))?
        {
            return Err(failed(DeviceProblem::Shared(program)));
        }
        // Only a regular file in a stand-alone simulator needs no keeper.
        let keeper = if guarded || !file.metadata().is_ok_and(|m| m.is_file()) {
            Some(
                Keeper::start(Arc::clone(&file), device.to_owned(), limits.hello)
                    .map_err(|error| failed(DeviceProblem::Keeper(error)))?,
            )
        } else {
            None
        };
        Ok(Self {
            program,
            limits,
            keeper,
            cleanup_before_launch: false,
            device: file,
            device_path: device.to_owned(),
            clean_up: None,
            last_clean_up: None,
            stuck: None,
            needs_cleanup: false,
            unlock_after: Instant::now(),
        })
    }

    /// Before launching a replacement, verify that the locked device is still
    /// the same and nobody else has opened it. Call [`Self::settle`] first.
    ///
    /// An unreadable count or a check taking over a second ends recovery.
    /// A vendor program can still open the device after this check.
    pub fn recheck(&self) -> Result<(), DeviceError> {
        let failed = |problem| DeviceError {
            path: self.device_path.clone(),
            problem,
        };
        if self.stuck.is_some()
            || self.clean_up.is_some()
            || self.needs_cleanup
            || self
                .last_clean_up
                .as_ref()
                .is_some_and(|end| !end.is_complete())
        {
            return Err(failed(DeviceProblem::Check(io::Error::other(
                "the previous camera process or its cleanup has not released the board",
            ))));
        }
        check_access(&self.device, &self.device_path)
    }

    /// Starts a process and checks its version. Both [`CameraProcess::survey`]
    /// and [`CameraProcess::open`] can open the board and ground its outputs.
    /// Even after a survey alone, finish the process and call [`Self::settle`].
    ///
    /// Waits for the cleanup after the previous process first.
    pub fn start(&mut self) -> Result<CameraProcess<'_>, StartError> {
        let (child, socket) =
            phases::measure("recorder-launch", None, || self.launch(Role::Serve))?;
        CameraProcess::new(self, child, socket).map_err(StartError::Program)
    }

    /// Looks for the board and its cameras with a process of its own, and waits for
    /// it. No pulse is sent, see [the module](self#looking-for-cameras) for what changes.
    ///
    /// Call [`Self::settle`] afterwards, also if cameras were found. Only that tells whether
    /// the outputs are safe and the board was given back.
    pub fn discover(&mut self) -> Search {
        let launched = phases::measure("recorder-launch", None, || self.launch(Role::Discover));
        let (mut child, socket) = match launched {
            Ok(launched) => launched,
            Err(mut error) => {
                let output = match &mut error {
                    StartError::NoAnswer { output, .. } => mem::take(output),
                    _ => Output::default(),
                };
                return Search {
                    found: Err(DiscoverError::Start(error)),
                    board_was_opened: false,
                    output,
                };
            }
        };
        let deadline = Instant::now() + self.limits.discover;
        let mut report = child.report(&socket, deadline, self.limits.kill);
        let output = child.output();
        let discovery = match report.message.take() {
            Some(FromCameras::Found(discovery)) => Some(discovery),
            _ => None,
        };
        let given_back = discovery.as_ref().is_some_and(|discovery| {
            let released = discovery.released.as_ref();
            released.is_none_or(|report| report.outputs_are_safe() && report.released.is_ok())
        });
        let board_was_opened = discovery
            .as_ref()
            .is_some_and(|discovery| discovery.released.is_some());
        if discovery.is_none() || board_was_opened {
            // The outputs are no longer as an earlier cleanup left them.
            self.last_clean_up = None;
        }
        if report.exit == Exit::StillRunning {
            self.stuck = Some(Stuck::Running(child));
        } else if !given_back {
            self.begin_clean_up(None);
        } else if board_was_opened {
            self.retired(true);
        } else {
            self.untouched();
        }
        let found = match discovery {
            Some(discovery) => search_result(discovery, report.exit, report.timed_out),
            None => Err(DiscoverError::NoAnswer(
                report.failure("the search for cameras"),
            )),
        };
        Search {
            found,
            board_was_opened,
            output,
        }
    }

    /// Starts a process for `role` and exchanges the versions with it.
    fn launch(&mut self, role: Role) -> Result<(Child, UnixStream), StartError> {
        self.settle();
        if let Some(stuck) = &self.stuck {
            return Err(stuck.error());
        }
        // A new search can make the outputs safe after a failed cleanup,
        // but must not bypass a refusal to open the board for that cleanup.
        if self.needs_cleanup {
            check_access(&self.device, &self.device_path)
                .map_err(|error| StartError::Program(io::Error::other(error)))?;
        }

        let deadline = Instant::now() + self.limits.hello;
        let started = Child::start_until(&self.program, role, &self.device, None, deadline);
        let (mut child, socket) = started.map_err(|(error, stuck)| {
            if let Some(stuck) = stuck {
                self.remember_stuck(stuck);
            }
            StartError::Program(error)
        })?;
        self.cleanup_before_launch = self.keeper.as_deref().is_some_and(Keeper::owes_cleanup);
        let mut may_have_begun = false;
        let error = match child.greet(&socket, deadline, self.keeper.as_deref()) {
            Err(GreetError::Keeper(error)) => {
                child.kill(self.limits.kill);
                StartError::Program(error)
            }
            Ok(()) => return Ok((child, socket)),
            Err(GreetError::Wrong(wrong)) => {
                child.kill(self.limits.kill);
                StartError::Version(wrong)
            }
            Err(GreetError::NoAnswer) => {
                // A closed connection means that the process is about to end.
                let closed = Instant::now() < deadline;
                // If the recorder itself was held up, the process may have got its answer
                // long ago. A search begins at once then.
                may_have_begun = role == Role::Discover && !closed;
                let grace = if closed {
                    self.limits.exit
                } else {
                    Duration::ZERO
                };
                let mut exit = child.wait(grace);
                if exit == Exit::StillRunning {
                    exit = child.kill(self.limits.kill);
                }
                StartError::NoAnswer {
                    exit,
                    output: child.output(),
                    timed_out: !closed,
                }
            }
        };
        if child.wait(Duration::ZERO) == Exit::StillRunning {
            self.stuck = Some(Stuck::Running(child));
        } else if may_have_begun {
            self.begin_clean_up(None);
        } else if !matches!(error, StartError::Program(_)) {
            self.untouched();
        }
        Err(error)
    }

    /// Waits until the outputs are safe or cannot be made so, and returns what the
    /// cleanup after the last process that used the board has reached. Without one,
    /// none was necessary.
    pub fn settle(&mut self) -> Option<&CleanUpEnd> {
        self.wait_for_clean_up();
        if let Some(mut stuck) = self.stuck.take() {
            if !stuck.ended() {
                self.remember_stuck(stuck);
            } else if let Stuck::Running(child) = stuck {
                // Only now is the stuck process known to have exited.
                self.keep_device();
                if let Err(error) = check_access(&self.device, &self.device_path) {
                    // The keeper must still check access for itself at recorder
                    // exit. Preserve the cleaner's original failure and launch.
                    if !child.is_cleanup() || self.last_clean_up.is_none() {
                        self.last_clean_up = Some(CleanUpEnd::failed(error.to_string()));
                    }
                } else {
                    self.begin_clean_up(None);
                    self.wait_for_clean_up();
                }
            }
        }
        self.last_clean_up.as_ref()
    }

    fn remember_stuck(&mut self, stuck: Stuck) {
        // An ungreeted process cannot supersede a failed cleanup. A live
        // process, on the other hand, can invalidate even a safe output report.
        if self.last_clean_up.as_ref().is_none_or(|end| match &stuck {
            Stuck::Starting(_) => end.is_complete(),
            Stuck::Running(_) => end.outputs_are_safe(),
        }) {
            self.last_clean_up = Some(CleanUpEnd::failed(stuck.error().to_string()));
        }
        self.stuck = Some(stuck);
    }

    fn wait_for_clean_up(&mut self) {
        if let Some(clean_up) = self.clean_up.take() {
            let (end, stuck) = clean_up.wait();
            self.cleaned_up(end, stuck);
        }
    }

    fn cleaned_up(&mut self, end: CleanUpEnd, stuck: Option<Stuck>) {
        if end.is_complete() && stuck.is_none() {
            self.needs_cleanup = false;
        } else {
            self.keep_device();
        }
        self.last_clean_up = Some(end);
        self.stuck = stuck;
    }

    fn untouched(&self) {
        if !self.cleanup_before_launch {
            self.retired(true);
        }
    }

    fn retired(&self, released: bool) {
        if let Some(keeper) = &self.keeper {
            keeper.retired(released);
        }
    }

    /// A process has ended without giving the board back.
    fn keep_device(&mut self) {
        self.needs_cleanup = true;
        self.unlock_after = Instant::now() + BOARD_SETTLES;
    }

    /// The previous process has ended. Until the cleanup is complete the device stays open.
    fn begin_clean_up(&mut self, launch: Option<LaunchId>) {
        match CleanUp::start(
            &self.program,
            &self.limits,
            &self.device,
            &self.device_path,
            self.keeper.clone(),
            launch,
        ) {
            Ok(clean_up) => self.clean_up = Some(clean_up),
            Err(end) => {
                self.keep_device();
                self.last_clean_up = Some(*end);
            }
        }
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        self.settle();
        if let Some(Stuck::Running(child)) = self.stuck.take() {
            let program = self.program.clone();
            let limits = self.limits.clone();
            let device = Arc::clone(&self.device);
            let path = self.device_path.clone();
            let keeper = self.keeper.clone();
            let worker = thread::Builder::new().name("wait for cameras".into());
            let waiting = worker.spawn(move || {
                child.reap();
                // Only now can another process touch the board. Try once, even
                // if the process that was stuck was itself a cleanup.
                if check_access(&device, &path).is_ok() {
                    clean_up::run_to_end(&program, &limits, &device, &path, keeper.as_deref());
                }
                thread::sleep(BOARD_SETTLES);
                drop(device);
            });
            if waiting.is_err() {
                // Without a waiter only the end of the recorder can release it.
                mem::forget(Arc::clone(&self.device));
            }
            return;
        }
        thread::sleep(self.unlock_after.saturating_duration_since(Instant::now()));
    }
}

/// The board cannot be used, and nothing was done with it.
#[derive(Debug)]
pub struct DeviceError {
    path: PathBuf,
    problem: DeviceProblem,
}

#[derive(Debug)]
enum DeviceProblem {
    Open(io::Error),
    Lock(io::Error),
    Keeper(io::Error),
    Check(io::Error),
    InUse,
    /// With a program that does not know the lock.
    Shared(String),
}

impl DeviceError {
    /// Whether another recorder, search or program has the board. It can be free a moment
    /// later.
    pub fn is_in_use(&self) -> bool {
        matches!(
            self.problem,
            DeviceProblem::InUse | DeviceProblem::Shared(_)
        )
    }
}

const LAUNCH_ADVICE: &str = ". Check the system load. Once no program is using the board, run \
                             `cam-recorder list` before trying to record";

fn launch_advice(error: &io::Error) -> &'static str {
    match error.kind() {
        // A socket read with a timeout can return WouldBlock on Linux.
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => LAUNCH_ADVICE,
        _ => "",
    }
}

impl fmt::Display for DeviceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let path = self.path.display();
        match &self.problem {
            DeviceProblem::Open(_) => write!(
                f,
                "cannot open the frame grabber {path}. Is the board plugged in? Also \
                 check that its driver is loaded and \
                 that you have access"
            ),
            DeviceProblem::Lock(_) => write!(f, "cannot lock the frame grabber {path}"),
            DeviceProblem::Keeper(error) => write!(
                f,
                "cannot protect the frame grabber if the recorder dies: {error}{}",
                launch_advice(error)
            ),
            DeviceProblem::Check(error) => write!(
                f,
                "cannot verify exclusive access to the frame grabber {path}: {error}{}",
                launch_advice(error)
            ),
            DeviceProblem::InUse => write!(
                f,
                "the frame grabber {path} is in use by another recording or another search \
                 for cameras, or by a camera process left over from one. Wait for any recording \
                 or search to finish and try again. If the camera process stays, save your work \
                 and restart the computer"
            ),
            DeviceProblem::Shared(program) => write!(
                f,
                "the frame grabber {path} is in use by {program}. To open it as well would \
                 stop a recording of that program, so try again when it has ended"
            ),
        }
    }
}

impl Error for DeviceError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match &self.problem {
            DeviceProblem::Open(error)
            | DeviceProblem::Lock(error)
            | DeviceProblem::Keeper(error)
            | DeviceProblem::Check(error) => Some(error),
            DeviceProblem::InUse | DeviceProblem::Shared(_) => None,
        }
    }
}

/// No camera process runs, and none has used a camera.
#[derive(Debug)]
pub enum StartError {
    Program(io::Error),
    Version(WrongHello),
    /// The program did not send its version.
    NoAnswer {
        exit: Exit,
        /// For stderr only. The error itself can enter a session log.
        output: Output,
        /// The startup deadline had passed before the supervisor could confirm a version.
        timed_out: bool,
    },
    /// An earlier process could not be ended, and it may still use the board.
    PreviousStillRuns {
        id: u32,
    },
}

impl fmt::Display for StartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Program(error) => write!(
                f,
                "cannot start the camera program: {error}{}",
                launch_advice(error)
            ),
            Self::Version(wrong) => write!(f, "cannot use the camera program: {wrong}"),
            Self::NoAnswer {
                exit, timed_out, ..
            } => {
                if *timed_out {
                    write!(f, "the camera program did not answer in time: {exit}")?;
                } else {
                    write!(f, "the camera program did not answer: {exit}")?;
                }
                if *exit == Exit::Code(LIBRARY_MISSING) {
                    f.write_str(
                        ", because a library is missing: install the version of the Framegrabber \
                         SDK that this release needs",
                    )?;
                } else if *timed_out && *exit != Exit::StillRunning {
                    f.write_str(LAUNCH_ADVICE)?;
                }
                Ok(())
            }
            Self::PreviousStillRuns { id } => write!(
                f,
                "the earlier camera process {id} cannot be ended, the computer probably needs a \
                 restart"
            ),
        }
    }
}

impl Error for StartError {}

/// What [`Supervisor::discover`] has reached.
#[derive(Debug)]
pub struct Search {
    pub found: Result<Inventory, DiscoverError>,
    /// Whether the search has told what it did to the outputs. If not, and
    /// [`Supervisor::settle`] returns nothing, nobody has checked them.
    pub board_was_opened: bool,
    /// The library of the vendor prints here what its errors leave out. No error in `found`
    /// repeats it.
    pub output: Output,
}

/// A release report still describes the outputs after a crash. Only a
/// timely normal exit and a successful release authorize using the inventory.
fn search_result(
    discovery: Discovery,
    exit: Exit,
    timed_out: bool,
) -> Result<Inventory, DiscoverError> {
    let Discovery { found, released } = discovery;
    let mut failures = Vec::new();
    if timed_out {
        failures.push("the search for cameras did not end in time".to_owned());
    } else if exit != Exit::Reason(ExitReason::Finished) {
        failures.push(format!("{exit} after reporting the search result"));
    }
    if let Some(report) = released {
        if let Err(error) = report.triggers_stopped {
            failures.push(format!(
                "could not stop frame triggers during the search: {error}"
            ));
        }
        if let Err(error) = report.acknowledgement_low {
            failures.push(format!(
                "could not lower the acknowledgement during the search: {error}"
            ));
        }
        if let Err(error) = report.released {
            failures.push(format!(
                "could not release the board after the search: {error}"
            ));
        }
    }
    if failures.is_empty() {
        return found.map_err(DiscoverError::Cameras);
    }
    match found {
        Ok(inventory) => Err(DiscoverError::Incomplete {
            inventory: Box::new(inventory),
            reason: failures.join("; "),
            release_failure_only: !timed_out
                && matches!(
                    exit,
                    Exit::Reason(ExitReason::Finished | ExitReason::OutputsUnknown)
                ),
        }),
        Err(error) => {
            failures.push(error.to_string());
            Err(DiscoverError::NoAnswer(failures.join("; ")))
        }
    }
}

/// Why [`Supervisor::discover`] cannot authorize using the cameras.
#[derive(Debug)]
pub enum DiscoverError {
    Start(StartError),
    /// The board or the cameras could not be read.
    Cameras(CameraError),
    /// The search reported an inventory but failed to release the board or
    /// finish normally and on time. The inventory is for display only.
    Incomplete {
        inventory: Box<Inventory>,
        reason: String,
        /// The search ended on time with a release problem and no other
        /// failure. A crash or timeout is independent of the output state.
        release_failure_only: bool,
    },
    /// The process failed to answer or ended unexpectedly.
    NoAnswer(String),
}

impl fmt::Display for DiscoverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Start(error) => error.fmt(f),
            Self::Cameras(error) => error.fmt(f),
            Self::NoAnswer(reason) | Self::Incomplete { reason, .. } => f.write_str(reason),
        }
    }
}

impl Error for DiscoverError {}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, mpsc};

    use super::*;

    #[test]
    fn a_keeper_timeout_explains_how_to_check_before_recording() {
        for kind in [io::ErrorKind::TimedOut, io::ErrorKind::WouldBlock] {
            let device = DeviceError {
                path: "board".into(),
                problem: DeviceProblem::Keeper(kind.into()),
            };
            let launch = StartError::Program(kind.into());
            for message in [device.to_string(), launch.to_string()] {
                assert!(message.contains("system load"), "{message}");
                assert!(
                    message.contains("no program is using the board"),
                    "{message}"
                );
                assert!(message.contains("cam-recorder list"), "{message}");
            }
        }
        let other = DeviceError {
            path: "board".into(),
            problem: DeviceProblem::Keeper(io::Error::other("wrong reply")),
        };
        assert!(!other.to_string().contains("system load"));
        let missing = StartError::Program(io::ErrorKind::NotFound.into());
        assert!(!missing.to_string().contains("cam-recorder list"));
    }

    #[test]
    fn a_crash_after_a_complete_search_answer_is_reported() {
        let inventory = Inventory {
            board: cam_recorder_camera_protocol::BoardFacts {
                serial: "synthetic".into(),
                model: "board".into(),
                applet: "applet".into(),
                sdk_version: "test".into(),
            },
            connection: None,
            front_reference_high: Ok(true),
            cameras: Vec::new(),
        };
        let crash = Exit::Signal(libc::SIGSEGV);
        let discovery = Discovery {
            found: Ok(inventory.clone()),
            released: None,
        };
        let error =
            search_result(discovery.clone(), Exit::Reason(ExitReason::Finished), true).unwrap_err();
        assert!(error.to_string().contains("did not end in time"), "{error}");
        let displays_inventory = |error: &DiscoverError| matches!(error, DiscoverError::Incomplete { inventory: shown, release_failure_only: false, .. } if **shown == inventory);
        assert!(displays_inventory(&error));
        let error = search_result(discovery, crash, false).unwrap_err();
        assert!(error.to_string().contains(&crash.to_string()), "{error}");
        assert!(displays_inventory(&error));
        let failure = CameraError::failed("no board");
        let discovery = Discovery {
            found: Err(failure),
            released: None,
        };
        let error = search_result(discovery, crash, false)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("no board") && error.contains(&crash.to_string()),
            "{error}"
        );
    }

    #[test]
    fn device_errors_tell_the_operator_what_to_check() {
        let device = tempfile::NamedTempFile::new().unwrap();
        let open = |path: &Path| Supervisor::new(CameraProgram::default(), path, Limits::default());
        let missing = open(&device.path().join("missing"))
            .unwrap_err()
            .to_string();
        assert!(
            missing.contains("plugged in") && missing.contains("driver is loaded"),
            "{missing}"
        );
        let _owner = open(device.path()).unwrap();
        let busy = open(device.path()).unwrap_err().to_string();
        assert!(
            busy.contains("camera process") && busy.contains("restart"),
            "{busy}"
        );
    }

    #[test]
    fn recovery_requires_the_same_locked_simulated_device_and_a_complete_cleanup() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("device");
        let original = root.path().join("original");
        File::create(&path).unwrap();
        let mut supervisor =
            Supervisor::new(CameraProgram::default(), &path, Limits::default()).unwrap();
        supervisor.recheck().unwrap();
        std::fs::rename(&path, &original).unwrap();
        assert!(supervisor.recheck().is_err());
        File::create(&path).unwrap();
        assert!(supervisor.recheck().is_err());
        std::fs::rename(&original, &path).unwrap();
        supervisor.recheck().unwrap();
        supervisor.last_clean_up = Some(CleanUpEnd::failed("synthetic".into()));
        let error = supervisor.recheck().unwrap_err();
        assert!(error.to_string().contains("cleanup"));
        assert!(!error.is_in_use());
    }

    #[test]
    fn cleanup_can_allow_recovery_without_releasing_the_device_early() {
        let device = tempfile::NamedTempFile::new().unwrap();
        let mut supervisor =
            Supervisor::new(CameraProgram::default(), device.path(), Limits::default()).unwrap();
        let exit = Instant::now();
        supervisor.keep_device();
        let complete = CleanUpEnd {
            launch: None,
            exit_error: None,
            report: Ok(cam_recorder_camera_protocol::ReleaseReport {
                triggers_stopped: Ok(()),
                acknowledgement_low: Ok(()),
                released: Ok(()),
            }),
            output: Output::default(),
        };
        supervisor.cleaned_up(complete, None);
        supervisor.recheck().unwrap();
        drop(supervisor);
        assert!(exit.elapsed() >= BOARD_SETTLES);
        device.as_file().try_lock().unwrap();
    }

    #[test]
    fn a_stalled_spawn_does_not_hold_up_a_start_or_cleanup() {
        for cleanup in [false, true] {
            let device = tempfile::NamedTempFile::new().unwrap();
            let gate = Arc::new(Mutex::new(()));
            let blocked = gate.lock().unwrap();
            let program = CameraProgram {
                path: "/bin/sh".into(),
                arguments: ["-c", "exec sleep 60"].map(Into::into).into(),
                before_spawn: Some(Arc::clone(&gate)),
                ..CameraProgram::default()
            };
            let limits = Limits {
                hello: Duration::from_millis(50),
                clean_up: Duration::from_millis(50),
                ..Limits::default()
            };
            let mut supervisor = Supervisor::new(program, device.path(), limits).unwrap();
            let (done, ended) = mpsc::channel();
            let work = thread::spawn(move || {
                if cleanup {
                    supervisor.begin_clean_up(None);
                } else {
                    assert!(supervisor.start().is_err());
                }
                assert!(!supervisor.settle().unwrap().outputs_are_safe());
                assert!(supervisor.start().is_err());
                drop(supervisor);
                done.send(()).unwrap();
            });
            let result = ended.recv_timeout(Duration::from_secs(5));
            let locked = device.as_file().try_lock();
            drop(blocked);
            work.join().unwrap();
            result.unwrap();
            assert!(matches!(locked, Err(TryLockError::WouldBlock)));
            wait_for_unlock(device.as_file());
        }
    }

    #[test]
    fn only_a_stalled_cleanup_spawn_gets_one_late_greeting() {
        use cam_recorder_camera_protocol::{Hello, ReleaseReport, encode};

        // Even a successful late attempt must not turn a timeout into permission
        // to restart. The worker's original child receives no greeting at all.
        let mut reply = Hello::of_this_process().into_bytes().to_vec();
        reply.extend(
            encode(FromCameras::CleanedUp(ReleaseReport {
                triggers_stopped: Ok(()),
                acknowledgement_low: Ok(()),
                released: Ok(()),
            }))
            .unwrap(),
        );
        let answer = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(answer.path(), reply).unwrap();
        for (cleanup, detached) in [(false, false), (true, false), (true, true)] {
            let device = tempfile::NamedTempFile::new().unwrap();
            let trace = tempfile::NamedTempFile::new().unwrap();
            let gate = Arc::new(Mutex::new(()));
            let blocked = gate.lock().unwrap();
            let script = r#"
                dd bs=1 count="$BYTES" >> "$TRACE" 2>/dev/null
                if [ "$0" = clean-up ]; then exec cat "$ANSWER" >&0; fi
            "#;
            let program = CameraProgram {
                path: "/bin/sh".into(),
                arguments: ["-c", script].map(Into::into).into(),
                environment: vec![
                    ("BYTES".into(), Hello::BYTES.to_string().into()),
                    ("TRACE".into(), trace.path().into()),
                    ("ANSWER".into(), answer.path().into()),
                ],
                before_spawn: Some(Arc::clone(&gate)),
                stalled_spawns: None,
            };
            let limits = Limits {
                hello: Duration::from_millis(100),
                clean_up: Duration::from_millis(250),
                ..Limits::default()
            };
            let mut supervisor = Supervisor::new(program, device.path(), limits).unwrap();
            let launch = LaunchId::default();
            if cleanup {
                supervisor.begin_clean_up(Some(launch.clone()));
            } else {
                assert!(supervisor.start().is_err());
            }
            let failure = supervisor.settle().unwrap().clone();
            assert!(failure.report.is_err());
            assert_eq!(failure.launch, cleanup.then_some(launch));
            assert!(supervisor.start().is_err());
            assert_eq!(trace.as_file().metadata().unwrap().len(), 0);
            if detached {
                drop(supervisor);
                assert!(matches!(
                    device.as_file().try_lock(),
                    Err(TryLockError::WouldBlock)
                ));
                drop(blocked);
            } else {
                drop(blocked);
                let deadline = Instant::now() + Duration::from_secs(5);
                while supervisor.stuck.is_some() {
                    assert!(Instant::now() < deadline);
                    thread::sleep(Duration::from_millis(1));
                    assert_eq!(supervisor.settle(), Some(&failure));
                }
                assert_eq!(supervisor.settle(), Some(&failure));
                assert!(supervisor.recheck().is_err());
                if cleanup {
                    // A subsequent manual launch which never reached its
                    // greeting cannot replace evidence about the last user.
                    let blocked = gate.lock().unwrap();
                    assert!(supervisor.start().is_err());
                    assert_eq!(supervisor.settle(), Some(&failure));
                    drop(blocked);
                }
                drop(supervisor);
            }
            wait_for_unlock(device.as_file());
            let expected = if cleanup {
                Hello::of_this_process().into_bytes().to_vec()
            } else {
                Vec::new()
            };
            assert_eq!(std::fs::read(trace.path()).unwrap(), expected);
        }
    }

    const MOCK_CLEAN_UP: Duration = Duration::from_secs(1);

    fn stuck_process(device: &Path, trace: &Path) -> (Supervisor, UnixStream) {
        // The camera process records its exit after EOF. Cleanup records its
        // start, then refuses to answer so it has to be killed at its deadline.
        let script = r#"
            if [ "$0" = serve ]; then read line; fi
            echo "$0" >> "$TRACE"
            if [ "$0" = clean-up ]; then while read line; do :; done; fi
        "#;
        let program = CameraProgram {
            path: "/bin/sh".into(),
            arguments: ["-c", script].map(Into::into).into(),
            environment: vec![("TRACE".into(), trace.into())],
            ..CameraProgram::default()
        };
        let limits = Limits {
            clean_up: MOCK_CLEAN_UP,
            ..Limits::default()
        };
        let mut supervisor = Supervisor::new(program, device, limits).unwrap();
        let (child, input) =
            Child::start(&supervisor.program, Role::Serve, &supervisor.device, None).unwrap();
        // Stand in for a process still in the driver after SIGKILL.
        supervisor.stuck = Some(Stuck::Running(child));
        (supervisor, input)
    }

    #[test]
    fn a_stuck_process_is_cleaned_up_after_it_ends_and_before_unlock() {
        let device = tempfile::NamedTempFile::new().unwrap();
        let trace = tempfile::NamedTempFile::new().unwrap();
        let (supervisor, input) = stuck_process(device.path(), trace.path());
        drop(supervisor);
        assert!(matches!(
            device.as_file().try_lock(),
            Err(TryLockError::WouldBlock)
        ));
        assert_eq!(trace.as_file().metadata().unwrap().len(), 0);
        let begin = Instant::now();
        drop(input);
        wait_for_unlock(device.as_file());
        assert_eq!(
            std::fs::read_to_string(trace.path()).unwrap(),
            "serve\nclean-up\n"
        );
        assert!(begin.elapsed() >= MOCK_CLEAN_UP + BOARD_SETTLES);
    }

    #[test]
    fn late_cleanup_never_opens_a_replacement_device() {
        for detached in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("device");
            let original = File::create(&path).unwrap();
            let trace = tempfile::NamedTempFile::new().unwrap();
            let (supervisor, input) = stuck_process(&path, trace.path());
            let mut supervisor = Some(supervisor);
            if detached {
                // Change the path after the waiter has taken over.
                drop(supervisor.take());
            }
            std::fs::rename(&path, root.path().join("original")).unwrap();
            File::create(&path).unwrap();
            let begin = Instant::now();
            drop(input);
            if let Some(mut supervisor) = supervisor {
                let Some(Stuck::Running(child)) = &mut supervisor.stuck else {
                    panic!("expected a camera process");
                };
                assert_ne!(child.wait(Duration::from_secs(5)), Exit::StillRunning);
                let end = supervisor.settle().unwrap();
                assert!(!end.outputs_are_safe());
                assert!(
                    end.report
                        .as_ref()
                        .unwrap_err()
                        .contains("file has changed")
                );
                assert!(matches!(supervisor.start(), Err(StartError::Program(_))));
            }
            wait_for_unlock(&original);
            assert!(begin.elapsed() >= BOARD_SETTLES);
            assert_eq!(std::fs::read_to_string(trace.path()).unwrap(), "serve\n");
        }
    }

    fn wait_for_unlock(device: &File) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while device.try_lock().is_err() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
    }
}
