//! A recorder and its camera process can both die while the board still writes.
//! A separate process holds the same locked file until the last camera process
//! has actually exited and the board has had time to stop. It uses no SDK.
//!
//! The recorder registers each discovery and capture process before sending
//! the greeting that permits camera access. A registration carries a pidfd.
//! Cleanup has a separate barrier so that it can proceed even if the keeper
//! stops answering. Only the recorder and its cleanup processes hold writers.
//! Only the recorder can vouch for a release. EOF, even after a clean camera
//! exit, is no such evidence.

mod orphan;

use std::{
    fs::{self, File},
    io::{self, IoSlice, IoSliceMut, Read, Write},
    mem::MaybeUninit,
    net::Shutdown,
    os::{
        fd::{AsFd, OwnedFd},
        unix::{fs::MetadataExt, net::UnixStream, process::CommandExt},
    },
    path::PathBuf,
    process::{self, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use cam_recorder_camera_protocol::Role;
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::retry_on_intr,
    net::{
        RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
        SendAncillaryMessage, SendFlags, recvmsg, sendmsg, sockopt::socket_peercred,
    },
    process::{Pid, PidfdFlags, getppid, getuid, pidfd_open},
};

use crate::{
    BOARD_SETTLES, CameraProgram, Limits, check_access,
    child::{ReadUntil, separate},
    clean_up,
};

pub const ARGUMENT: &str = "--keep-camera-device";
const BARRIER: u8 = b'B';
const DEVICE: u8 = b'D';
const CLEANER: u8 = b'C';
const WATCH: u8 = b'W';
const DISCOVER: u8 = b'F';
const UNVERIFIED: u8 = b'X';
const AUTHORIZE: u8 = b'A';
const SETTLE: u8 = b'S';
const RELEASED: u8 = b'R';

/// The recorder's end. Only a single launch or cleanup can be in progress.
#[derive(Debug)]
pub(crate) struct Keeper {
    socket: UnixStream,
    child: process::Child,
    failed: AtomicBool,
    retired: AtomicBool,
    barrier: Option<Arc<io::PipeWriter>>,
    device: Arc<File>,
    path: PathBuf,
}

impl Keeper {
    pub fn start(device: Arc<File>, path: PathBuf, limit: Duration) -> io::Result<Arc<Self>> {
        let deadline = Instant::now() + limit;
        let (socket, theirs) = UnixStream::pair()?;
        let (reader, writer) = io::pipe()?;
        let (send, receive) = mpsc::sync_channel(0);
        // As with the camera process, even exec itself can stall. A late
        // process never receives the file or a request to protect a camera.
        thread::Builder::new()
            .name("start device keeper".into())
            .spawn(move || {
                let mut command = Command::new("/proc/self/exe");
                command
                    .arg(ARGUMENT)
                    .stdin(OwnedFd::from(theirs))
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                // SAFETY: Both functions use only async-signal-safe system calls.
                unsafe {
                    command.pre_exec(|| {
                        separate()?;
                        block_termination()
                    })
                };
                if let Err(mpsc::SendError(Ok(mut late))) = send.send(command.spawn()) {
                    let _ = late.wait();
                }
            })?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        let child = receive.recv_timeout(remaining).map_err(|_| {
            io::Error::new(io::ErrorKind::TimedOut, "device keeper did not start")
        })??;
        let keeper = Arc::new(Self {
            socket,
            child,
            failed: AtomicBool::new(false),
            retired: AtomicBool::new(true),
            barrier: Some(Arc::new(writer)),
            device,
            path,
        });
        keeper.register(BARRIER, &reader, deadline)?;
        keeper.register(DEVICE, &keeper.device, deadline)?;
        Ok(keeper)
    }

    pub fn watch(&self, child: Pid, role: Role, deadline: Instant) -> io::Result<()> {
        let message = match role {
            Role::Serve => WATCH,
            Role::Discover => DISCOVER,
            Role::CleanUp => return Err(io::ErrorKind::InvalidInput.into()),
        };
        // The child has not been reaped. Its pid still belongs to it.
        self.register(message, &pidfd_open(child, PidfdFlags::empty())?, deadline)
    }

    /// One-way notification only. Neither a full socket nor a broken one
    /// can delay the cleanup greeting. The pipe still protects this helper.
    pub fn cleaning(&self, child: Pid) {
        self.retired.store(false, Ordering::SeqCst);
        if let Ok(fd) = pidfd_open(child, PidfdFlags::empty()) {
            let _ = self.send_file(CLEANER, &fd);
        }
    }

    fn send_file(&self, what: u8, file: &impl AsFd) -> io::Result<()> {
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut attachments = SendAncillaryBuffer::new(&mut space);
        let descriptors = [file.as_fd()];
        if !attachments.push(SendAncillaryMessage::ScmRights(&descriptors)) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let sent = retry_on_intr(|| {
            sendmsg(
                &self.socket,
                &[IoSlice::new(&[what])],
                &mut attachments,
                SendFlags::NOSIGNAL | SendFlags::DONTWAIT,
            )
        })?;
        if sent != 1 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        Ok(())
    }

    fn register(&self, what: u8, file: &impl AsFd, deadline: Instant) -> io::Result<()> {
        // After a timeout a late reply must never authorize the next process.
        if self.failed.swap(true, Ordering::SeqCst) {
            return Err(io::Error::other("lost contact with the device keeper"));
        }
        self.send_file(what, file)?;
        let mut reply = [0];
        ReadUntil {
            socket: &self.socket,
            deadline,
        }
        .read_exact(&mut reply)?;
        if reply == [UNVERIFIED] {
            return Err(io::Error::other(
                "cannot verify the identity of the camera process",
            ));
        }
        if reply != [what] || Instant::now() >= deadline {
            return Err(io::Error::other(
                "the device keeper did not confirm protection",
            ));
        }
        // Until this byte arrives even a confirmed registration requires
        // no orphan cleanup. A timed-out handshake never permits a greeting.
        if matches!(what, WATCH | DISCOVER) {
            // Starting the keeper and the helper can both take time. A
            // program ignoring our lock may have opened the board meanwhile.
            self.check_access()?;
            if Instant::now() >= deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            self.send(AUTHORIZE)?;
            self.retired.store(false, Ordering::SeqCst);
        }
        self.failed.store(false, Ordering::SeqCst);
        Ok(())
    }

    pub fn check_access(&self) -> io::Result<()> {
        check_access(&self.device, &self.path).map_err(io::Error::other)
    }

    fn send(&self, byte: u8) -> io::Result<()> {
        let written = rustix::net::send(
            &self.socket,
            &[byte],
            SendFlags::NOSIGNAL | SendFlags::DONTWAIT,
        )?;
        if written != 1 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        Ok(())
    }

    /// The recorder has made the outputs safe or finished its cleanup
    /// attempt. Keep the lock longer if the release was uncertain.
    pub fn retired(&self, released: bool) {
        self.retired.store(true, Ordering::SeqCst);
        if self.send(if released { RELEASED } else { SETTLE }).is_err() {
            self.failed.store(true, Ordering::SeqCst);
        }
    }

    pub fn owes_cleanup(&self) -> bool {
        !self.retired.load(Ordering::SeqCst)
    }

    pub fn cleanup_barrier(&self) -> Option<Arc<io::PipeWriter>> {
        self.barrier.clone()
    }

    pub fn lost(&self) -> bool {
        self.failed.load(Ordering::SeqCst) || ready(&self.socket)
    }
}

impl Drop for Keeper {
    fn drop(&mut self) {
        // The channel may be broken, but a normal end still does not
        // require cleanup by the keeper. The pipe has no other messages.
        if let Some(writer) = self.barrier.take()
            && self.retired.load(Ordering::SeqCst)
        {
            let _ = retry_on_intr(|| rustix::io::write(&*writer, &[RELEASED]));
        }
        let _ = self.socket.shutdown(Shutdown::Write);
        let deadline = Instant::now() + BOARD_SETTLES + Duration::from_millis(100);
        loop {
            match self.child.try_wait() {
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(1)),
                Ok(None) => break,
                _ => return,
            }
        }
        // An orphan cleanup or an uninterruptible wait can outlast the
        // recorder. Never kill the last holder of the device.
        let pid = Pid::from_child(&self.child);
        let _ = thread::Builder::new()
            .name("wait for device keeper".into())
            .spawn(move || {
                use rustix::process::{WaitId, WaitIdOptions, waitid};
                let _ = retry_on_intr(|| waitid(WaitId::Pid(pid), WaitIdOptions::EXITED));
            });
    }
}

// Block the same requests to end as the camera process, before exec and
// before any worker can be created. Neither process can outlive SIGKILL.
fn block_termination() -> io::Result<()> {
    let mut set = MaybeUninit::uninit();
    // SAFETY: sigemptyset initializes the set before it is extended with
    // valid signal numbers and read. No previous mask is requested.
    let result = unsafe {
        libc::sigemptyset(set.as_mut_ptr());
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGQUIT] {
            libc::sigaddset(set.as_mut_ptr(), signal);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, set.as_ptr(), std::ptr::null_mut())
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(result))
    }
}

/// A private mode of the same installed recorder. No device name, program
/// name or process id is accepted from the command line.
pub fn serve(program: CameraProgram, path: PathBuf) -> io::Result<()> {
    let socket = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    let parent = recorder(&socket)?;
    socket.set_read_timeout(Some(Limits::default().hello))?;
    let (BARRIER, Some(barrier)) = receive(&socket)? else {
        return Err(io::ErrorKind::InvalidData.into());
    };
    let mut socket = socket;
    socket.set_write_timeout(Some(Duration::from_secs(1)))?;
    socket.write_all(&[BARRIER])?;
    let (DEVICE, Some(fd)) = receive(&socket)? else {
        return Err(io::ErrorKind::InvalidData.into());
    };
    let device = Arc::new(File::from(fd));
    if !same_file(device.metadata()?, fs::metadata(&path)?) || device.try_lock().is_err() {
        return Err(io::Error::other(
            "the recorder did not share the locked device",
        ));
    }
    socket.set_read_timeout(None)?;
    socket.write_all(&[DEVICE])?;

    let mut pending = None;
    let mut watching: Option<orphan::Camera> = None;
    let mut settles = Instant::now();
    while connected(&socket, &parent) {
        let Ok(message) = receive(&socket) else { break };
        if let Some(previous) = &watching
            && !ready(&previous.fd)
        {
            // Nothing can replace a live process, including a release report.
            break;
        }
        match message {
            (CLEANER, Some(process)) => {
                // The recorder may already be dead when the keeper
                // receives this pidfd. The cleaner inherited the barrier.
                if let Some(cleaner) = orphan::Camera::cleaner(process, &program.path, &barrier) {
                    watching = Some(cleaner);
                }
            }
            (role @ (WATCH | DISCOVER), Some(process)) if pending.is_none() => {
                let camera = if role == WATCH {
                    let Some(camera) = orphan::Camera::capture(process, &program.path, &parent)
                    else {
                        let _ = socket.write_all(&[UNVERIFIED]);
                        break;
                    };
                    camera
                } else {
                    orphan::Camera::discovery(process)
                };
                pending = Some(camera);
                if socket.write_all(&[role]).is_err() {
                    break;
                }
            }
            (AUTHORIZE, None) if pending.is_some() => {
                if watching.is_some() {
                    // Cleanup can start promptly, but even a successful cleanup
                    // cannot shorten the delay after an uncertain DMA stop.
                    settles = Instant::now() + BOARD_SETTLES;
                }
                watching = pending.take();
            }
            (RELEASED, None) => watching = None,
            (SETTLE, None) => {
                watching = None;
                settles = Instant::now() + BOARD_SETTLES;
            }
            _ => break,
        }
    }
    if let Some(process) = watching {
        let orphan = parent_died(&parent, &barrier);
        if orphan {
            process.finish();
        }
        process.wait();
        settles = Instant::now() + BOARD_SETTLES;
        if orphan && needs_cleanup(&barrier) && check_access(&device, &path).is_ok() {
            // Never recurse into another keeper. No acquisition is possible
            // in cleanup. A stuck cleanup still owns the locked device.
            let end = clean_up::run_to_end(&program, &Limits::default(), &device, &path, None);
            if !end.is_complete() {
                settles = Instant::now() + BOARD_SETTLES;
            }
        }
    }
    thread::sleep(settles.saturating_duration_since(Instant::now()));
    Ok(())
}

/// A stopped cleanup can keep the pipe open. Watch the recorder itself
/// before waiting for EOF, so a verified helper can be resumed. A normal
/// retirement marker stops this wait even while the recorder is still alive.
fn parent_died(parent: &OwnedFd, barrier: &OwnedFd) -> bool {
    loop {
        let mut pair = [
            PollFd::new(parent, PollFlags::IN),
            PollFd::new(barrier, PollFlags::IN),
        ];
        if retry_on_intr(|| poll(&mut pair, None)).is_ok() {
            if pair[1].revents().contains(PollFlags::IN) && !needs_cleanup(barrier) {
                return false;
            }
            if pair[0].revents().intersects(PollFlags::IN | PollFlags::HUP) {
                return true;
            }
            if pair[1].revents().contains(PollFlags::HUP) {
                // The kernel can close files before it reports exit.
                wait_for_exit(parent);
                return true;
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// EOF requires closure of *every* writer, including a cleanup helper
/// that survived the recorder. An explicit retirement means that cleanup
/// has already been handled even if the recorder itself is still alive.
fn needs_cleanup(barrier: &OwnedFd) -> bool {
    loop {
        let mut message = [0];
        match retry_on_intr(|| rustix::io::read(barrier, &mut message)) {
            Ok(0) => return true,
            Ok(1) if message == [RELEASED] => return false,
            _ => thread::sleep(Duration::from_millis(100)),
        }
    }
}

fn same_file(a: fs::Metadata, b: fs::Metadata) -> bool {
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

/// Direct invocation with a terminal, a pipe, or a socket from an unrelated
/// program must never start a cleanup.
fn recorder(socket: &UnixStream) -> io::Result<OwnedFd> {
    let peer = socket_peercred(socket)?;
    let parent = pidfd_open(peer.pid, PidfdFlags::empty())?;
    if getppid() != Some(peer.pid)
        || getuid() != peer.uid
        || !same_file(
            fs::metadata("/proc/self/exe")?,
            fs::metadata(format!("/proc/{}/exe", peer.pid.as_raw_nonzero()))?,
        )
        || ready(&parent)
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(parent)
}

fn receive(socket: &UnixStream) -> io::Result<(u8, Option<OwnedFd>)> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut attachments = RecvAncillaryBuffer::new(&mut space);
    let mut message = [0];
    let received = retry_on_intr(|| {
        recvmsg(
            socket,
            &mut [IoSliceMut::new(&mut message)],
            &mut attachments,
            RecvFlags::CMSG_CLOEXEC,
        )
    })?;
    if received.bytes != 1 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    let file = attachments.drain().find_map(|attachment| match attachment {
        RecvAncillaryMessage::ScmRights(mut rights) => rights.next(),
        _ => None,
    });
    Ok((message[0], file))
}

fn connected(socket: &UnixStream, parent: &OwnedFd) -> bool {
    let mut pair = [
        PollFd::new(socket, PollFlags::IN),
        PollFd::new(parent, PollFlags::IN),
    ];
    retry_on_intr(|| poll(&mut pair, None)).is_ok() && pair[0].revents().contains(PollFlags::IN)
}

fn ready(file: &impl AsFd) -> bool {
    let mut process = [PollFd::new(file, PollFlags::IN)];
    matches!(
        retry_on_intr(|| poll(&mut process, Some(&Timespec::default()))),
        Ok(1)
    )
}

fn wait_for_exit(process: &OwnedFd) {
    loop {
        let mut fds = [PollFd::new(process, PollFlags::IN)];
        if retry_on_intr(|| poll(&mut fds, None)).is_ok()
            && fds[0].revents().intersects(PollFlags::IN | PollFlags::HUP)
        {
            return;
        }
        // A failure to poll is no proof that DMA ended.
        thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Supervisor,
        child::{Child, GreetError},
    };

    #[test]
    fn the_keeper_refuses_a_socket_without_the_recorder_as_parent() {
        let (socket, _peer) = UnixStream::pair().unwrap();
        assert_eq!(
            recorder(&socket).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn a_recorder_without_the_keeper_entry_point_cannot_open_a_guarded_device() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let result = Supervisor::guarded(CameraProgram::default(), file.path(), Limits::default());
        assert!(matches!(
            result.unwrap_err().problem,
            crate::DeviceProblem::Keeper(_)
        ));
        file.as_file().try_lock().unwrap();
    }

    #[test]
    fn a_replacement_during_keeper_startup_prevents_camera_authorization() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("device");
        let device = Arc::new(File::create(&path).unwrap());
        device.try_lock().unwrap();
        check_access(&device, &path).unwrap();
        let (socket, mut peer) = UnixStream::pair().unwrap();
        let keeper = Keeper {
            socket,
            child: Command::new("true").spawn().unwrap(),
            failed: AtomicBool::new(false),
            retired: AtomicBool::new(true),
            barrier: None,
            device,
            path: path.clone(),
        };
        fs::rename(&path, dir.path().join("old")).unwrap();
        File::create(&path).unwrap();
        peer.write_all(&[WATCH]).unwrap();
        let result = keeper.watch(
            rustix::process::getpid(),
            Role::Serve,
            Instant::now() + Duration::from_secs(2),
        );
        assert!(result.is_err());
        assert_eq!(receive(&peer).unwrap().0, WATCH);
        assert!(!ready(&peer), "no authorization follows the registration");
    }

    #[test]
    fn a_missing_acknowledgement_prevents_the_greeting_and_a_late_one_cannot_be_reused() {
        let (socket, mut peer) = UnixStream::pair().unwrap();
        let child = Command::new("true").spawn().unwrap();
        let keeper = Keeper {
            socket,
            child,
            failed: AtomicBool::new(false),
            retired: AtomicBool::new(true),
            barrier: None,
            device: Arc::new(tempfile::tempfile().unwrap()),
            path: PathBuf::new(),
        };
        let camera = CameraProgram {
            path: "/bin/sh".into(),
            arguments: ["-c", "read line"].map(Into::into).into(),
            ..CameraProgram::default()
        };
        let device = Arc::new(tempfile::tempfile().unwrap());
        let (child, input) = Child::start(&camera, Role::Serve, &device, None).unwrap();
        let (request, camera_end) = UnixStream::pair().unwrap();
        let deadline = Instant::now() + Duration::from_millis(100);
        assert!(matches!(
            child.greet(&request, deadline, Some(&keeper)),
            Err(GreetError::Keeper(_))
        ));
        assert!(!ready(&camera_end));
        let (what, process) = receive(&peer).unwrap();
        assert_eq!(what, WATCH);
        assert!(process.is_some());
        peer.write_all(&[WATCH]).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        assert!(matches!(
            child.greet(&request, deadline, Some(&keeper)),
            Err(GreetError::Keeper(_))
        ));
        assert!(!ready(&camera_end));
        drop(input);
    }

    #[test]
    fn a_cleanup_can_reach_the_board_even_when_the_keeper_cannot_answer() {
        for disconnect in [true, false] {
            let device = tempfile::NamedTempFile::new().unwrap();
            let trace = tempfile::NamedTempFile::new().unwrap();
            let (socket, peer) = UnixStream::pair().unwrap();
            let (hold, release) = io::pipe().unwrap();
            let child = Command::new("/bin/sh")
                .args(["-c", "read line"])
                .stdin(hold)
                .spawn()
                .unwrap();
            let (reader, writer) = io::pipe().unwrap();
            let mut keeper = Keeper {
                socket,
                child,
                failed: AtomicBool::new(false),
                retired: AtomicBool::new(false),
                barrier: Some(Arc::new(writer)),
                device: Arc::new(device.reopen().unwrap()),
                path: device.path().to_owned(),
            };
            keeper.device.try_lock().unwrap();
            if disconnect {
                peer.shutdown(Shutdown::Both).unwrap();
            }
            assert!(keeper.child.try_wait().unwrap().is_none());
            let cleaner = CameraProgram {
                path: "/bin/sh".into(),
                arguments: ["-c", r#"dd bs=1 count=1 of="$TRACE" 2>/dev/null"#]
                    .map(Into::into)
                    .into(),
                environment: vec![("TRACE".into(), trace.path().into())],
                ..CameraProgram::default()
            };
            let limits = Limits {
                clean_up: Duration::from_secs(2),
                ..Limits::default()
            };
            // Only reception of a greeting allows a cleanup to use the board.
            // This fake does not report success.
            let (end, stuck) = clean_up::run(
                &cleaner,
                &limits,
                &keeper.device,
                &keeper.path,
                Some(&keeper),
            );
            assert!(!end.is_complete() && stuck.is_none());
            assert_eq!(trace.as_file().metadata().unwrap().len(), 1);
            assert!(keeper.child.try_wait().unwrap().is_none());
            drop(release);
            drop(reader);
            drop(keeper);
        }
    }

    /// The keeper is still watching the last process to use the board.
    fn watch_device(supervisor: &mut Supervisor) -> (UnixStream, OwnedFd) {
        let (socket, peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (reader, writer) = io::pipe().unwrap();
        supervisor.keeper = Some(Arc::new(Keeper {
            socket,
            child: Command::new("true").spawn().unwrap(),
            failed: AtomicBool::new(false),
            retired: AtomicBool::new(false),
            barrier: Some(Arc::new(writer)),
            device: Arc::clone(&supervisor.device),
            path: supervisor.device_path.clone(),
        }));
        (peer, OwnedFd::from(reader))
    }

    #[test]
    fn a_manual_helper_that_never_used_the_board_preserves_the_keeper_obligation() {
        use crate::{CleanUpEnd, DiscoverError, LaunchId, Outputs, StartError};
        use cam_recorder_camera_protocol::{CameraError, Discovery, FromCameras, Hello, encode};

        enum Reply {
            WrongVersion,
            Eof,
            Untouched,
        }

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("device");
        let answer = root.path().join("answer");
        let trace = root.path().join("greeting");
        File::create(&path).unwrap();
        let program = CameraProgram {
            path: "/bin/sh".into(),
            arguments: [
                "-c",
                r#"
                dd bs=1 count="$BYTES" of="$TRACE" 2>/dev/null
                exec cat "$ANSWER" >&0
            "#,
            ]
            .map(Into::into)
            .into(),
            environment: vec![
                ("BYTES".into(), Hello::BYTES.to_string().into()),
                ("TRACE".into(), trace.clone().into()),
                ("ANSWER".into(), answer.clone().into()),
            ],
            ..CameraProgram::default()
        };
        let hello = Hello::of_this_process();
        for pending in [true, false] {
            let mut supervisor =
                Supervisor::new(program.clone(), &path, Limits::default()).unwrap();
            let (mut peer, barrier) = watch_device(&mut supervisor);
            // An earlier cleanup failed. Only a greeted cleanup could have
            // told the keeper that its own fallback was no longer necessary.
            let mut failure = CleanUpEnd::failed("earlier cleanup failed".into());
            failure.launch = Some(LaunchId::default());
            supervisor.cleaned_up(failure.clone(), None);
            if !pending {
                supervisor.retired(false);
                assert_eq!(receive(&peer).unwrap().0, SETTLE);
            }
            for (role, registration) in [(Role::Serve, WATCH), (Role::Discover, DISCOVER)] {
                for reply in [Reply::WrongVersion, Reply::Eof, Reply::Untouched] {
                    let bytes = match reply {
                        Reply::WrongVersion => Hello {
                            version: 0,
                            ..hello
                        }
                        .into_bytes()
                        .to_vec(),
                        Reply::Eof => Vec::new(),
                        Reply::Untouched => {
                            let mut bytes = hello.into_bytes().to_vec();
                            if role == Role::Discover {
                                bytes.extend(
                                    encode(FromCameras::Found(Discovery {
                                        found: Err(CameraError::failed("no board")),
                                        released: None,
                                    }))
                                    .unwrap(),
                                );
                            }
                            bytes
                        }
                    };
                    fs::write(&answer, bytes).unwrap();
                    peer.write_all(&[registration]).unwrap();
                    if role == Role::Serve {
                        match reply {
                            Reply::WrongVersion => {
                                assert!(matches!(supervisor.start(), Err(StartError::Version(_))))
                            }
                            Reply::Eof => assert!(matches!(
                                supervisor.start(),
                                Err(StartError::NoAnswer { .. })
                            )),
                            Reply::Untouched => assert_eq!(
                                supervisor.start().unwrap().abort().outputs,
                                Outputs::Untouched
                            ),
                        }
                    } else {
                        let found = supervisor.discover().found;
                        match reply {
                            Reply::WrongVersion => assert!(matches!(
                                found,
                                Err(DiscoverError::Start(StartError::Version(_)))
                            )),
                            Reply::Eof => assert!(matches!(
                                found,
                                Err(DiscoverError::Start(StartError::NoAnswer { .. }))
                            )),
                            Reply::Untouched => {
                                assert!(matches!(found, Err(DiscoverError::Cameras(_))))
                            }
                        }
                    }
                    let (message, child) = receive(&peer).unwrap();
                    assert_eq!(message, registration);
                    assert!(child.is_some());
                    assert_eq!(receive(&peer).unwrap().0, AUTHORIZE);
                    assert_eq!(fs::read(&trace).unwrap(), hello.into_bytes());
                    assert_eq!(supervisor.settle(), Some(&failure));
                    assert!(supervisor.recheck().is_err());
                    if !pending {
                        assert_eq!(receive(&peer).unwrap().0, RELEASED);
                    }
                    assert!(!ready(&peer), "no earlier obligation was retired");
                }
            }
            drop(supervisor);
            assert_eq!(needs_cleanup(&barrier), pending);
        }
    }

    #[test]
    fn ungreeted_cleanup_attempts_leave_the_keeper_responsible() {
        for missing in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("device");
            let moved = root.path().join("moved");
            File::create(&path).unwrap();
            let stalls = Arc::new(std::sync::Mutex::new(0));
            let program = CameraProgram {
                path: "/bin/sh".into(),
                arguments: ["-c", "read line"].map(Into::into).into(),
                stalled_spawns: Some(Arc::clone(&stalls)),
                ..CameraProgram::default()
            };
            let limits = Limits {
                clean_up: Duration::from_millis(50),
                ..Limits::default()
            };
            let mut supervisor = Supervisor::new(program, &path, limits).unwrap();
            let (peer, barrier) = watch_device(&mut supervisor);
            if missing {
                // A failed access check must prevent even the second spawn.
                fs::rename(&path, &moved).unwrap();
            }
            let launch = crate::LaunchId::default();
            supervisor.begin_clean_up(Some(launch.clone()));
            let failure = supervisor.settle().unwrap().clone();
            assert!(failure.report.is_err());
            assert_eq!(failure.launch, Some(launch));
            let deadline = Instant::now() + Duration::from_secs(5);
            while supervisor.stuck.is_some() {
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(1));
                assert_eq!(supervisor.settle(), Some(&failure));
            }
            assert_eq!(*stalls.lock().unwrap(), if missing { 1 } else { 2 });
            if missing {
                fs::rename(&moved, &path).unwrap();
            }
            check_access(&supervisor.device, &path).unwrap();
            assert!(supervisor.recheck().is_err());
            assert!(!ready(&peer), "no cleaner or retirement was announced");
            drop(supervisor);
            assert!(needs_cleanup(&barrier));
        }
    }

    #[test]
    fn an_ungreeted_cleaner_reaped_after_device_replacement_keeps_orphan_protection() {
        use crate::{CleanUpEnd, LaunchId, child::Stuck};

        for detached in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("device");
            File::create(&path).unwrap();
            let program = CameraProgram {
                path: "/bin/sh".into(),
                arguments: ["-c", "read line"].map(Into::into).into(),
                ..CameraProgram::default()
            };
            let mut supervisor = Supervisor::new(program, &path, Limits::default()).unwrap();
            let (mut peer, barrier) = watch_device(&mut supervisor);
            let keeper = supervisor.keeper.as_ref().unwrap();
            let (child, input) = Child::start(
                &supervisor.program,
                Role::CleanUp,
                &supervisor.device,
                keeper.cleanup_barrier(),
            )
            .unwrap();
            child.announce_cleanup(keeper);
            assert_eq!(receive(&peer).unwrap().0, CLEANER);
            fs::rename(&path, root.path().join("original")).unwrap();
            File::create(&path).unwrap();
            // The access check before the greeting failed and killing the
            // cleaner has not ended it yet. EOF stands in for its actual exit.
            let denied = check_access(&supervisor.device, &path).unwrap_err();
            let mut failure = CleanUpEnd::failed(denied.to_string());
            failure.launch = Some(LaunchId::default());
            supervisor.cleaned_up(failure.clone(), Some(Stuck::Running(child)));
            if detached {
                drop(supervisor);
                drop(input);
            } else {
                drop(input);
                let Some(Stuck::Running(child)) = supervisor.stuck.as_mut() else {
                    unreachable!()
                };
                assert_ne!(
                    child.wait(Duration::from_secs(5)),
                    crate::Exit::StillRunning
                );
                assert_eq!(supervisor.settle(), Some(&failure));
                assert!(supervisor.recheck().is_err());
                drop(supervisor);
            }
            // No second cleaner or retirement, even after the waiter exits.
            assert_eq!(peer.read(&mut [0]).unwrap(), 0);
            assert!(needs_cleanup(&barrier));
        }
    }

    #[test]
    fn a_cleanup_inherits_the_barrier_until_its_actual_exit() {
        let (reader, writer) = io::pipe().unwrap();
        let barrier = OwnedFd::from(reader);
        let program = CameraProgram {
            path: "/bin/sh".into(),
            arguments: ["-c", "read line"].map(Into::into).into(),
            ..CameraProgram::default()
        };
        let device = Arc::new(tempfile::tempfile().unwrap());
        let (mut child, input) =
            Child::start(&program, Role::CleanUp, &device, Some(Arc::new(writer))).unwrap();
        assert!(!ready(&barrier));
        drop(input);
        assert_ne!(
            child.wait(Duration::from_secs(5)),
            crate::Exit::StillRunning
        );
        assert!(ready(&barrier));
        assert!(needs_cleanup(&barrier));
    }
}
