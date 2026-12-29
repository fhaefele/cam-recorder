//! The side of the camera process.
//!
//! A program that knows some cameras implements [`CameraDriver`], [`Cameras`] and
//! [`CapturedImage`], and its `main` calls [`run`]. Everything else is here: the
//! conversation with the recorder, the threads, the order of a start and a stop,
//! and a safe end whatever happens.
//!
//! # Threads
//!
//! | Thread | Calls the cameras for | If it hangs |
//! | --- | --- | --- |
//! | main | open, start, stop, close | The recorder ends the process after its time limit. |
//! | capture | images, one group at a time | The recorder misses groups. |
//! | acknowledgement | the output | The recorder misses the answer. |
//! | front input, counters, pulses | readings | The recorder misses samples. |
//! | guards, one for each output | switching it off after the alarm | The process ends after its limit. |
//! | copies | nothing | |
//! | receiver, sender, watch | nothing | |
//!
//! No thread waits for another one that calls the cameras, except the main thread
//! at a stop. So the acknowledgement, the grants and the groups go on while a
//! camera setting takes long.
//!
//! # End
//!
//! The process ends itself if the recorder ends, gives no sign of life or does not
//! read for [`READING_LIMIT`], or sends something wrong, if a signal asks for it, if an
//! output cannot be switched off within [`SWITCH_OFF_LIMIT`] or raising the
//! acknowledgement takes as long, or if a thread panics. The
//! guards then stop the pulses and lower the acknowledgement at once, and the main thread
//! gives the board back. After [`ENDING_LIMIT`] the process ends in any case, also if every
//! call hangs. While the board is being opened this takes up to
//! [`CameraDriver::LONGEST_OPENING`] longer. If an output may still be on, the exit
//! reason says so.

mod acknowledgement;
mod alarm;
mod cameras;
mod capture;
mod contact;
mod copying;
mod front_input;
mod link_errors;
mod outbox;
mod outputs;
mod report;
mod session;
mod signals;
mod slots;
mod switch;

use std::{
    env,
    io::{self, Read, Write},
    os::{fd::OwnedFd, unix::net::UnixStream},
    panic,
    sync::{Arc, mpsc::channel},
    thread::{self, JoinHandle},
    time::Duration,
};

use cam_recorder_camera_protocol::{ExitReason, FromCameras, Hello, ReleaseReport, Role, send_all};
use rustix::process::{Pid, PidfdFlags, getppid, pidfd_open};

use crate::{
    alarm::{Alarm, Sources, exit},
    capture::BoundaryRequest,
    outbox::Outbox,
    outputs::{Output, Outputs},
    session::{Session, Shared},
    slots::Slots,
};

pub use alarm::{ENDING_LIMIT, answer};
pub use cameras::{CameraDriver, Cameras, CapturedImage, ImageFacts, OpenFailure};
pub use link_errors::LinkErrorCounts;
pub use outbox::READING_LIMIT;
pub use outputs::SWITCH_OFF_LIMIT;
pub use signals::tool;

/// How long the first bytes of the recorder may take.
pub const HELLO_LIMIT: Duration = Duration::from_secs(5);
/// How long a process lives at most that only cleans up or looks for cameras.
/// Opening a board and looking for cameras twice takes less.
pub const SHORT_RUN_LIMIT: Duration = Duration::from_secs(10);

/// Serves the recorder as the last argument of this program says.
///
/// The recorder starts the program with the socket as standard input. This is the
/// first thing that `main` calls, and it never returns.
pub fn run(driver: impl CameraDriver) -> ! {
    let mut arguments = env::args().skip(1);
    let role = arguments.next_back();
    let role = role.and_then(|argument| Role::from_argument(&argument));
    // Before any thread and before anything that must not be left half done.
    let signals = alarm::keep_files().and_then(|()| signals::block());
    let failure = match (role, alarm::take_socket(), signals) {
        (_, _, Err(error)) => error,
        (Some(Role::Serve), Ok(socket), Ok(signals)) => serve(driver, socket, signals),
        // Both take only a short time. Nobody else would do the work of a cleanup, and
        // the board must not stay open after a discovery.
        (Some(Role::CleanUp), Ok(socket), Ok(_)) => report(&socket, || {
            let report = driver.clean_up();
            (report.outputs_are_safe(), FromCameras::CleanedUp(report))
        }),
        (Some(Role::Discover), Ok(socket), Ok(_)) => report(&socket, || {
            cam_recorder_images::phases::init();
            let discovery = match arguments.next_back().as_deref() {
                Some(cam_recorder_camera_protocol::IDENTITIES_ARGUMENT) => driver.identities(),
                _ => driver.discover(),
            };
            let released = discovery.released.as_ref();
            let safe = released.is_none_or(ReleaseReport::outputs_are_safe);
            (safe, FromCameras::Found(discovery))
        }),
        // A recorder of another release may ask for something new. It learns the reason
        // from the versions.
        (None, Ok(socket), Ok(_)) => match greet(&socket) {
            Ok(_) => io::Error::new(io::ErrorKind::InvalidInput, "nobody knows this request"),
            Err(error) => error,
        },
        (_, Err(_), _) => {
            let text = "this program is a part of cam-recorder and is started by it";
            io::Error::new(io::ErrorKind::InvalidInput, text)
        }
    };
    let _ = writeln!(io::stderr(), "camera process: {failure}");
    std::process::exit(1)
}

/// Returns only if the process has too few resources to begin.
fn serve<D: CameraDriver>(driver: D, socket: UnixStream, signals: OwnedFd) -> io::Error {
    let recorder = match greet(&socket) {
        Ok(hello) => hello.process_id,
        Err(error) => return error,
    };
    cam_recorder_images::phases::init();
    let begin = move || {
        let recorder = i32::try_from(recorder).ok().and_then(Pid::from_raw);
        let recorder = recorder.ok_or(io::ErrorKind::InvalidData)?;
        let watched = pidfd_open(recorder, PidfdFlags::empty())?;
        // If the recorder has ended already, another process can have its number.
        if getppid() != Some(recorder) {
            exit(ExitReason::RecorderGone);
        }
        // Everything that a safe end needs is there before the board is touched.
        let alarm = Arc::new(Alarm::new()?);
        let outputs = Arc::new(Outputs::new(Arc::clone(&alarm)));
        let out = Outbox::start(socket.try_clone()?, Arc::clone(&alarm))?;
        for output in Output::ALL {
            let outputs = Arc::clone(&outputs);
            spawn("guard output", move || outputs.guard(output))?;
        }
        let (acknowledgement, commands) = channel();
        let acknowledging = {
            let (outputs, out) = (Arc::clone(&outputs), out.clone());
            spawn("acknowledgement", move || {
                acknowledgement::serve(&outputs, &commands, &out);
            })?
        };
        let shared = Arc::new(Shared {
            alarm: Arc::clone(&alarm),
            out,
            outputs,
            slots: Slots::default(),
            boundary: BoundaryRequest::default(),
            acknowledgement,
        });
        let (work, received) = channel();
        {
            let sources = Sources {
                socket: socket.try_clone()?,
                recorder: watched,
                signals,
            };
            let (shared, work) = (Arc::clone(&shared), work.clone());
            spawn("watch", move || {
                let Shared {
                    alarm,
                    out,
                    outputs,
                    ..
                } = &*shared;
                alarm::watch(&sources, alarm, out, outputs, &work, D::LONGEST_OPENING);
            })?;
        }
        let print = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            alarm.raise(ExitReason::Panicked);
            print(info);
        }));
        let for_reader = Arc::clone(&shared);
        spawn("receive messages", move || {
            session::read(&socket, &for_reader, &work);
        })?;
        Ok((shared, acknowledging, received))
    };
    match begin() {
        Ok((shared, acknowledging, received)) => {
            let outputs = Arc::clone(&shared.outputs);
            let mut session = Session::new(driver, shared, acknowledging);
            // A panic would otherwise end the process before the outputs are safe.
            let _ = panic::catch_unwind(panic::AssertUnwindSafe(|| session.run(&received)));
            if outputs.is_opening() {
                // Nobody has the cameras, so only a cleanup can switch anything off.
                outputs.exit(ExitReason::Panicked);
            }
            loop {
                thread::park();
            }
        }
        Err(error) => error,
    }
}

/// Does the only work of this process, sends its message and ends. `work` says
/// whether all outputs are off as well.
fn report(socket: &UnixStream, work: impl FnOnce() -> (bool, FromCameras)) -> io::Error {
    if let Err(error) = greet(socket) {
        return error;
    }
    let limit = spawn("limit", || {
        thread::sleep(SHORT_RUN_LIMIT);
        exit(ExitReason::OutputsUnknown)
    });
    if let Err(error) = limit {
        return error;
    }
    let result = panic::catch_unwind(panic::AssertUnwindSafe(work));
    let Ok((outputs_are_safe, message)) = result else {
        exit(ExitReason::OutputsUnknown)
    };
    let reason = if outputs_are_safe {
        ExitReason::Finished
    } else {
        ExitReason::OutputsUnknown
    };
    if let Err(error) = report::send(socket, message) {
        let _ = writeln!(
            io::stderr(),
            "camera process: cannot send the report: {error}"
        );
        if outputs_are_safe {
            exit(ExitReason::RecorderGone);
        }
    }
    exit(reason)
}

/// Exchanges the versions. Nothing of the hardware was used before.
fn greet(mut socket: &UnixStream) -> io::Result<Hello> {
    send_all(socket, &Hello::of_this_process().into_bytes())?;
    let mut bytes = [0; Hello::BYTES];
    socket.set_read_timeout(Some(HELLO_LIMIT))?;
    if socket.read_exact(&mut bytes).is_err() {
        exit(ExitReason::RecorderGone);
    }
    socket.set_read_timeout(None)?;
    // The recorder explains a mismatch from our greeting. Writing to stderr
    // here could block before the watch thread exists.
    Ok(Hello::from_bytes(&bytes).unwrap_or_else(|_| exit(ExitReason::OtherVersion)))
}

fn spawn<T: Send + 'static>(
    name: &str,
    work: impl FnOnce() -> T + Send + 'static,
) -> io::Result<JoinHandle<T>> {
    thread::Builder::new().name(name.to_owned()).spawn(work)
}
