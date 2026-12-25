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
    CameraName::{self, Camera1, Camera2},
    PixelFormat::{Mono8, Mono12},
};

use crate::synthetic::{allocate, assert_holds, delivered, fill, layout};

const ROLE: &str = "CAM_RECORDER_IMAGES_TEST_CAMERA_PROCESS";
const PATIENCE: Duration = Duration::from_secs(30);

const POOL: u64 = 1;
const GRANT: u64 = 2;
const FILL: u64 = 3;
const STOP_WHILE_FILLING: u64 = 4;

const FILLED: u64 = 1;
const EXHAUSTED: u64 = 2;
const FILLING: u64 = 3;

fn send(mut socket: &UnixStream, message: [u64; 5]) {
    let bytes: Vec<u8> = message.into_iter().flat_map(u64::to_le_bytes).collect();
    socket.write_all(&bytes).unwrap();
}

fn receive(mut socket: &UnixStream) -> io::Result<[u64; 5]> {
    let mut bytes = [0; 40];
    socket.read_exact(&mut bytes)?;
    let mut numbers = bytes
        .chunks(8)
        .map(|field| u64::from_le_bytes(field.try_into().unwrap()));
    Ok(std::array::from_fn(|_| numbers.next().unwrap()))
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
        let [request, first, second, third, _] = match receive(&socket) {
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
            GRANT => pool
                .add_grant(Grant {
                    generation: first,
                    slot: second as u32,
                    number: third,
                })
                .unwrap(),
            FILL => match pool.begin() {
                Ok(slot) => {
                    drop(slot);
                    let filled = fill(pool, first, &[Camera1, Camera2]);
                    let cameras = filled.cameras.iter().map(|&camera| 1 << camera as u64);
                    send(
                        &socket,
                        [
                            FILLED,
                            filled.grant.generation,
                            u64::from(filled.grant.slot),
                            filled.grant.number,
                            cameras.sum(),
                        ],
                    );
                }
                Err(BeginError::Exhausted { .. }) => send(&socket, [EXHAUSTED, 0, 0, 0, 0]),
                Err(error) => panic!("{error}"),
            },
            STOP_WHILE_FILLING => {
                let mut slot = pool.begin().unwrap();
                let image = slot.images().next().unwrap();
                let source = delivered(first, image.camera(), image.shape());
                image.fill(&source).unwrap();
                send(&socket, [FILLING, 0, 0, 0, 0]);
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
        send(&self.socket, [POOL, 0, 0, 0, 0]);
        pool.send_to(&self.socket).unwrap();
    }

    fn grant_all(&self, pool: &ImagePool) {
        while let Some(grant) = pool.grant() {
            let slot = u64::from(grant.slot);
            send(
                &self.socket,
                [GRANT, grant.generation, slot, grant.number, 0],
            );
        }
    }

    /// `None` if the camera process has no slot.
    fn fill(&self, group: u64) -> Option<FilledSlot> {
        send(&self.socket, [FILL, group, 0, 0, 0]);
        let [answer, generation, slot, number, cameras] = receive(&self.socket).unwrap();
        (answer == FILLED).then(|| FilledSlot {
            grant: Grant {
                generation,
                slot: slot as u32,
                number,
            },
            cameras: CameraName::ALL
                .into_iter()
                .filter(|&camera| cameras & (1 << camera as u64) != 0)
                .collect(),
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
    send(&camera.socket, [STOP_WHILE_FILLING, 10, 0, 0, 0]);
    assert_eq!(receive(&camera.socket).unwrap()[0], FILLING);
    camera.child.kill().unwrap();
    assert_eq!(camera.child.wait().unwrap().signal(), Some(9));

    let last = pool.accept(sent).unwrap();
    pool.reclaim_granted();
    assert_eq!(pool.usage().free, 2);
    let next = CameraProcess::start(&pool);
    next.grant_all(&pool);
    assert_eq!(
        pool.accept(forgotten.clone()).unwrap_err(),
        InvalidMessage::NotGranted(forgotten.grant)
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
