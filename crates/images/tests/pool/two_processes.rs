//! The recorder and the camera process as two real processes.
//!
//! The test program starts itself again as camera process, with one end of the
//! conversation as standard input.

use std::{
    collections::BTreeSet,
    env,
    io::{self, ErrorKind, Read, Write},
    os::{
        fd::{AsFd, OwnedFd},
        unix::{net::UnixStream, process::ExitStatusExt},
    },
    process::{Child, Command, Stdio},
    thread,
    time::Duration,
};

use cam_recorder_images::{
    BeginError, CameraPool, FilledSlot, Grant, ImageLease, ImagePool, InvalidMessage,
};
use cam_recorder_model::{
    CameraName::{Camera1, Camera2},
    PixelFormat::{Mono8, Mono12},
};

use crate::synthetic::{allocate, assert_holds, connect, delivered, fill, layout};

const ROLE: &str = "CAM_RECORDER_IMAGES_TEST_CAMERA_PROCESS";
const RECORDER: &str = "CAM_RECORDER_IMAGES_TEST_RECORDER_WIDTH";
const PATIENCE: Duration = Duration::from_secs(30);

/// A pool follows.
const POOL: u8 = 1;
/// A grant follows.
const GRANT: u8 = 2;
/// The number of the group follows, for this request and the next.
const FILL: u8 = 3;
const STOP_WHILE_FILLING: u8 = 4;

/// A filled slot follows.
const FILLED: u8 = 1;
const NO_SLOT: u8 = 2;
const FILLING: u8 = 3;

fn send(mut socket: &UnixStream, kind: u8, content: &[u8]) {
    socket.write_all(&[&[kind], content].concat()).unwrap();
}

fn receive<const BYTES: usize>(mut socket: &UnixStream) -> io::Result<[u8; BYTES]> {
    let mut bytes = [0; BYTES];
    socket.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn receive_group(socket: &UnixStream) -> u64 {
    u64::from_le_bytes(receive(socket).unwrap())
}

/// Runs only when this test program was started as camera process.
#[test]
fn camera_process() {
    if env::var_os(ROLE).is_none() {
        return;
    }
    let socket = UnixStream::from(io::stdin().as_fd().try_clone_to_owned().unwrap());
    let mut pool = None;
    loop {
        let [request] = match receive(&socket) {
            Ok(request) => request,
            Err(error) if error.kind() == ErrorKind::UnexpectedEof => return,
            Err(error) => panic!("{error}"),
        };
        if request == POOL {
            // The old mapping goes first, as in a recorder that is short of memory.
            drop(pool.take());
            pool = Some(CameraPool::receive_from(&socket).unwrap());
            continue;
        }
        let pool = pool.as_ref().unwrap();
        match request {
            GRANT => {
                let grant = receive::<{ Grant::BYTES }>(&socket).unwrap();
                pool.add_grant(Grant::from_bytes(&grant).unwrap()).unwrap();
            }
            FILL => {
                let group = receive_group(&socket);
                match pool.begin() {
                    Ok(slot) => {
                        drop(slot);
                        let filled = fill(pool, group, &[Camera1, Camera2]);
                        send(&socket, FILLED, &filled.into_bytes());
                    }
                    Err(BeginError::NoGrantedSlot) => send(&socket, NO_SLOT, &[]),
                    Err(error) => panic!("{error}"),
                }
            }
            STOP_WHILE_FILLING => {
                let group = receive_group(&socket);
                let mut slot = pool.begin().unwrap();
                let image = slot.images().next().unwrap();
                let source = delivered(group, image.camera(), image.shape());
                image.fill(&source).unwrap();
                send(&socket, FILLING, &[]);
                thread::sleep(PATIENCE);
            }
            other => panic!("unknown request {other}"),
        }
    }
}

struct CameraProcess {
    child: Child,
    socket: UnixStream,
}

impl CameraProcess {
    fn start(pool: &ImagePool) -> Self {
        let (socket, theirs) = UnixStream::pair().unwrap();
        for end in [&socket, &theirs] {
            end.set_read_timeout(Some(PATIENCE)).unwrap();
        }
        let child = Command::new(env::current_exe().unwrap())
            .args(["--exact", "two_processes::camera_process"])
            .env(ROLE, "1")
            .stdin(Stdio::from(OwnedFd::from(theirs)))
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let process = Self { child, socket };
        process.give(pool);
        process
    }

    fn give(&self, pool: &ImagePool) {
        send(&self.socket, POOL, &[]);
        pool.send_to(&self.socket).unwrap();
    }

    fn grant_all(&self, pool: &ImagePool) {
        while let Some(grant) = pool.grant() {
            send(&self.socket, GRANT, &grant.into_bytes());
        }
    }

    /// `None` if the camera process has no slot.
    fn fill(&self, group: u64) -> Option<FilledSlot> {
        send(&self.socket, FILL, &group.to_le_bytes());
        let [answer] = receive(&self.socket).unwrap();
        (answer == FILLED).then(|| {
            let filled = receive::<{ FilledSlot::BYTES }>(&self.socket).unwrap();
            FilledSlot::from_bytes(&filled).unwrap()
        })
    }

    fn capture(&self, pool: &ImagePool, group: u64) -> ImageLease {
        pool.accept(self.fill(group).unwrap()).unwrap()
    }

    fn finish(self) {
        let Self { mut child, socket } = self;
        drop(socket);
        assert!(child.wait().unwrap().success());
    }
}

/// Runs only when this test program was started as another recorder.
///
/// It fills the first slot of its first pool and then gets the message about
/// the slot of the other recorder.
#[test]
fn recorder_process() {
    let Some(width) = env::var_os(RECORDER) else {
        return;
    };
    let width = width.to_str().unwrap().parse().unwrap();
    let socket = UnixStream::from(io::stdin().as_fd().try_clone_to_owned().unwrap());
    let pool = allocate(layout(&[(Camera1, width, 8, Mono8)]), 1).unwrap();
    let camera_side = connect(&pool);
    camera_side.add_grant(pool.grant().unwrap()).unwrap();
    let own = fill(&camera_side, 1, &[Camera1]).into_bytes();
    (&socket).write_all(&own).unwrap();

    let foreign = receive::<{ FilledSlot::BYTES }>(&socket).unwrap();
    let refused = pool.accept(FilledSlot::from_bytes(&foreign).unwrap());
    assert!(
        matches!(refused, Err(InvalidMessage::OtherPool { .. })),
        "{refused:?}"
    );
    pool.accept(FilledSlot::from_bytes(&own).unwrap()).unwrap();
}

#[test]
fn a_message_from_another_recorder_is_refused() {
    let recorders = ["16", "24"].map(|width| {
        let (socket, theirs) = UnixStream::pair().unwrap();
        socket.set_read_timeout(Some(PATIENCE)).unwrap();
        let child = Command::new(env::current_exe().unwrap())
            .args(["--exact", "two_processes::recorder_process"])
            .env(RECORDER, width)
            .stdout(Stdio::null())
            .stdin(Stdio::from(OwnedFd::from(theirs)))
            .spawn()
            .unwrap();
        (child, socket)
    });
    let messages = recorders
        .each_ref()
        .map(|(_, socket)| receive::<{ FilledSlot::BYTES }>(socket).unwrap());
    for ((mut child, mut socket), foreign) in recorders.into_iter().zip(messages.iter().rev()) {
        socket.write_all(foreign).unwrap();
        assert!(child.wait().unwrap().success());
    }
}

fn pool(slots: u32) -> ImagePool {
    let layout = layout(&[(Camera1, 2448, 64, Mono8), (Camera2, 1000, 33, Mono12)]);
    allocate(layout, slots).unwrap()
}

#[test]
fn images_cross_the_process_boundary_until_the_pool_is_exhausted() {
    let first = pool(3);
    let camera = CameraProcess::start(&first);
    camera.grant_all(&first);
    let mut kept: Vec<_> = (100..103)
        .map(|group| (group, camera.capture(&first, group)))
        .collect();
    assert_eq!(camera.fill(103), None);

    // One release makes room for one group.
    kept.remove(1);
    camera.grant_all(&first);
    kept.push((104, camera.capture(&first, 104)));
    assert_eq!(camera.fill(105), None);
    for (group, lease) in &kept {
        assert_eq!(lease.cameras(), &BTreeSet::from([Camera1, Camera2]));
        assert_holds(lease, *group);
    }

    // The tuned layout is smaller and gets a pool of its own.
    let second = allocate(
        layout(&[(Camera1, 640, 20, Mono8), (Camera2, 1000, 33, Mono12)]),
        1,
    )
    .unwrap();
    camera.give(&second);
    drop(first);
    camera.grant_all(&second);
    kept.push((200, camera.capture(&second, 200)));
    camera.finish();
    for (group, lease) in &kept {
        assert_holds(lease, *group);
    }
}

#[test]
fn a_killed_camera_process_costs_only_groups_not_accepted_before_reclaiming() {
    let pool = pool(4);
    let mut camera = CameraProcess::start(&pool);
    camera.grant_all(&pool);
    let kept = camera.capture(&pool, 7);
    let sent = camera.fill(8).unwrap();
    let forgotten = camera.fill(9).unwrap();
    send(&camera.socket, STOP_WHILE_FILLING, &10_u64.to_le_bytes());
    assert_eq!(receive(&camera.socket).unwrap(), [FILLING]);
    camera.child.kill().unwrap();
    assert_eq!(camera.child.wait().unwrap().signal(), Some(9));

    let last = pool.accept(sent).unwrap();
    pool.reclaim_granted();
    assert_eq!(pool.usage().free, 2);
    let next = CameraProcess::start(&pool);
    next.grant_all(&pool);
    let id = forgotten.id();
    assert_eq!(
        pool.accept(forgotten).unwrap_err(),
        InvalidMessage::NotGranted(id)
    );
    let after = [20, 21].map(|group| (group, next.capture(&pool, group)));
    assert_eq!(next.fill(22), None);
    next.finish();

    assert_holds(&kept, 7);
    assert_holds(&last, 8);
    for (group, lease) in &after {
        assert_holds(lease, *group);
    }
}
