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
//! | front input, counters | readings | The recorder misses samples. |
//! | receiver, sender | nothing | |
//! | watch | nothing | |
//!
//! No thread waits for another one that calls the cameras, except the main thread
//! at a stop. So the acknowledgement, the grants and the groups go on while a
//! camera setting takes long.
//!
//! # End
//!
//! The process ends itself if the recorder ends, does not read or sends something
//! wrong, or if a thread panics. Two threads then stop the pulses and lower the
//! acknowledgement at once, and the main thread gives the board back. After
//! [`ENDING_LIMIT`] the process ends in any case, also if every call hangs.

mod acknowledgement;
mod alarm;
mod cameras;
mod capture;
mod front_input;
mod hardware;
mod outbox;
mod session;
mod slots;

use std::{
    env,
    io::{self, Read, Write},
    os::unix::net::UnixStream,
    panic,
    sync::{Arc, mpsc::channel},
    thread::{self, JoinHandle},
    time::Duration,
};

use cam_recorder_camera_protocol::{ExitReason, FromCameras, Hello, Role, encode, send_all};
use rustix::process::{Pid, PidfdFlags, getppid, pidfd_open};

use crate::{
    alarm::{Alarm, exit},
    outbox::Outbox,
    session::{Session, Shared},
};

pub use alarm::ENDING_LIMIT;
pub use cameras::{CameraDriver, Cameras, CapturedImage, ImageFacts, OpenFailure};

/// How long the first bytes of the recorder may take.
const HELLO_LIMIT: Duration = Duration::from_secs(10);
/// How long a cleanup process lives at most. Opening a board and looking for
/// cameras twice takes less.
pub const CLEAN_UP_LIMIT: Duration = Duration::from_secs(20);

/// Serves the recorder as the last argument of this program says.
///
/// The recorder starts the program with the socket as standard input. This is the
/// first thing that `main` calls, and it never returns.
pub fn run(driver: impl CameraDriver) -> ! {
    let role = env::args().next_back();
    let role = role.and_then(|argument| Role::from_argument(&argument));
    let failure = match (role, alarm::take_socket()) {
        (Some(Role::Serve), Ok(socket)) => serve(driver, socket),
        (Some(Role::CleanUp), Ok(socket)) => clean_up(driver, &socket),
        (None, _) | (_, Err(_)) => {
            let text = "this program is a part of cam-recorder and is started by it";
            io::Error::new(io::ErrorKind::InvalidInput, text)
        }
    };
    let _ = writeln!(io::stderr(), "camera process: {failure}");
    std::process::exit(1)
}

/// Returns only if the process has too few resources to begin.
fn serve(driver: impl CameraDriver, socket: UnixStream) -> io::Error {
    let recorder = match greet(&socket) {
        Ok(hello) => hello.process_id,
        Err(error) => return error,
    };
    let begin = || {
        let recorder = i32::try_from(recorder).ok().and_then(Pid::from_raw);
        let recorder = recorder.ok_or(io::ErrorKind::InvalidData)?;
        let watched = pidfd_open(recorder, PidfdFlags::empty())?;
        // If the recorder has ended already, another process can have its number.
        if getppid() != Some(recorder) {
            exit(ExitReason::RecorderGone);
        }
        let alarm = Arc::new(Alarm::new()?);
        let shared = Arc::new(Shared::new(
            Arc::clone(&alarm),
            Outbox::start(socket.try_clone()?, Arc::clone(&alarm))?,
        ));
        let (work, received) = channel();
        {
            let (socket, alarm, work) = (socket.try_clone()?, Arc::clone(&alarm), work.clone());
            spawn("watch", move || {
                alarm::watch(&socket, &watched, &alarm, &work);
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
        Ok((shared, received))
    };
    match begin() {
        Ok((shared, received)) => {
            let session = Session::new(driver, shared);
            // A panic would otherwise end the process before the outputs are safe.
            let _ = panic::catch_unwind(panic::AssertUnwindSafe(|| session.run(&received)));
            loop {
                thread::park();
            }
        }
        Err(error) => error,
    }
}

fn clean_up(driver: impl CameraDriver, socket: &UnixStream) -> io::Error {
    if let Err(error) = greet(socket) {
        return error;
    }
    let limit = spawn("limit", || {
        thread::sleep(CLEAN_UP_LIMIT);
        exit(ExitReason::Hung)
    });
    if let Err(error) = limit {
        return error;
    }
    let report = driver.clean_up();
    if let Ok(bytes) = encode(FromCameras::CleanedUp(report)) {
        // The board is safe, even if the recorder is gone in the meantime.
        let _ = send_all(socket, &bytes);
    }
    exit(ExitReason::Finished)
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
    Hello::from_bytes(&bytes).map_err(|error| {
        let _ = writeln!(io::stderr(), "camera process: {error}");
        exit(ExitReason::OtherVersion)
    })
}

fn spawn<T: Send + 'static>(
    name: &str,
    work: impl FnOnce() -> T + Send + 'static,
) -> io::Result<JoinHandle<T>> {
    thread::Builder::new().name(name.to_owned()).spawn(work)
}
