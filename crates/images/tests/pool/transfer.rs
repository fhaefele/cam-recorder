use std::{
    collections::BTreeSet,
    error::Error,
    io::{ErrorKind, Write},
    os::unix::net::UnixStream,
    sync::mpsc,
    thread,
};

use cam_recorder_images::{
    AllocateError, BeginError, CameraImage, CameraPool, FreeError, ImageLease, ImagePool,
    ImageWriter, InvalidMessage, PageResidence, ReceiveError, SendError, Usage, WrongImageSize,
};
use cam_recorder_model::{
    CameraName::{Camera1, Camera2, Camera3, Camera4},
    PixelFormat::{Mono8, Mono10, Mono12},
};

use crate::synthetic::{
    allocate, assert_holds, connect, delivered, fill, layout, send_filled, send_grant, stored,
};

fn small_pool(slots: u32) -> ImagePool {
    allocate(
        layout(&[(Camera1, 21, 6, Mono8), (Camera3, 9, 5, Mono12)]),
        slots,
    )
    .unwrap()
}

#[test]
fn unequal_images_of_every_format_arrive_unchanged() {
    let pool = allocate(
        layout(&[
            (Camera1, 2447, 130, Mono8),
            (Camera2, 640, 480, Mono10),
            (Camera4, 33, 7, Mono12),
        ]),
        2,
    )
    .unwrap();
    let camera_side = connect(&pool);
    assert_eq!(camera_side.layout(), pool.layout());
    assert_eq!(camera_side.id(), pool.id());
    camera_side.add_grant(pool.grant().unwrap()).unwrap();

    // The cameras are copied at the same time.
    let slot = camera_side.begin().unwrap();
    thread::scope(|scope| {
        for image in slot.images() {
            scope.spawn(move || {
                let source = delivered(42, image.camera(), image.shape());
                image.fill(&source).unwrap();
            });
        }
    });
    let lease = pool.accept(slot.finish()).unwrap();

    assert_eq!(
        lease.cameras(),
        &BTreeSet::from([Camera1, Camera2, Camera4])
    );
    assert_holds(&lease, 42);
    assert!(lease.image(Camera3).is_none());

    let image = lease.image(Camera1).unwrap();
    let row_bytes = image.shape().row_bytes();
    let mut rows = vec![0; 3 * row_bytes];
    image.copy_rows(127..130, &mut rows);
    let whole = stored(42, Camera1, image.shape());
    assert_eq!(rows, whole[127 * row_bytes..]);
}

#[test]
fn a_slot_returns_only_after_the_last_lease() {
    let pool = small_pool(1);
    let camera_side = connect(&pool);
    camera_side.add_grant(pool.grant().unwrap()).unwrap();
    let history = pool
        .accept(fill(&camera_side, 5, &[Camera1, Camera3]))
        .unwrap();
    let segment = history.clone();

    drop(history);
    assert_eq!(pool.grant(), None);
    assert!(matches!(
        camera_side.begin(),
        Err(BeginError::NoGrantedSlot)
    ));
    assert_holds(&segment, 5);

    thread::spawn(move || drop(segment)).join().unwrap();
    camera_side.add_grant(pool.grant().unwrap()).unwrap();
    let next = pool
        .accept(fill(&camera_side, 6, &[Camera1, Camera3]))
        .unwrap();
    assert_holds(&next, 6);
}

#[test]
fn images_of_single_cameras_share_their_slot() {
    let pool = small_pool(1);
    let camera_side = connect(&pool);
    camera_side.add_grant(pool.grant().unwrap()).unwrap();
    let lease = pool
        .accept(fill(&camera_side, 9, &[Camera1, Camera3]))
        .unwrap();
    let [first, third] = [Camera1, Camera3].map(|camera| lease.camera_image(camera).unwrap());
    assert!(lease.camera_image(Camera2).is_none());
    drop(lease);

    // Every camera can be written on a thread of its own.
    let check = |handle: CameraImage, camera| {
        assert_eq!(handle.camera(), camera);
        assert_eq!(handle.image().shape(), handle.shape());
        let mut read = vec![0; handle.shape().bytes()];
        handle
            .image()
            .copy_rows(0..handle.shape().height(), &mut read);
        assert_eq!(read, stored(9, camera, handle.shape()));
    };
    thread::spawn(move || check(first, Camera1)).join().unwrap();
    assert_eq!(pool.usage().retained, 1);
    check(third, Camera3);
    assert_eq!(pool.usage().free, 1);
}

#[test]
fn a_camera_without_an_image_has_no_handle() {
    let pool = small_pool(1);
    let camera_side = connect(&pool);
    camera_side.add_grant(pool.grant().unwrap()).unwrap();
    let lease = pool.accept(fill(&camera_side, 9, &[Camera3])).unwrap();
    assert!(lease.camera_image(Camera1).is_none());
    assert!(lease.camera_image(Camera3).is_some());
}

#[test]
fn a_filled_slot_is_accepted_only_once() {
    let pool = small_pool(1);
    let camera_side = connect(&pool);
    let grant = pool.grant().unwrap();
    let first = grant.id();
    camera_side.add_grant(grant).unwrap();
    let sent = send_filled(fill(&camera_side, 8, &[Camera1]));
    let refused = |pool: &ImagePool| pool.accept(sent.receive()).unwrap_err();

    let other = small_pool(1);
    let _granted = other.grant().unwrap();
    assert_eq!(
        refused(&other),
        InvalidMessage::OtherPool {
            current: other.id(),
            grant: first
        }
    );
    assert_eq!(other.usage().granted, 1);

    let lease = pool.accept(sent.receive()).unwrap();
    assert_eq!(refused(&pool), InvalidMessage::NotGranted(first));
    drop(lease);
    // The only slot is granted again, but the old message does not count for it.
    let again = pool.grant().unwrap();
    assert_ne!(again.id(), first);
    assert_eq!(refused(&pool), InvalidMessage::NotGranted(first));
    assert_eq!(pool.usage().granted, 1);
}

#[test]
fn the_camera_side_refuses_grants_that_would_share_a_slot() {
    let pool = small_pool(1);
    let camera_side = connect(&pool);
    let grant = send_grant(pool.grant().unwrap());
    camera_side.add_grant(grant.receive()).unwrap();
    let slot = camera_side.begin().unwrap();

    // The recorder takes the slot back too early and grants it again.
    pool.reclaim_granted();
    let early = pool.grant().unwrap();
    let id = early.id();
    assert_eq!(
        camera_side.add_grant(early),
        Err(InvalidMessage::AlreadyGranted(id))
    );
    let _filled = slot.finish();
    assert_eq!(
        camera_side.add_grant(grant.receive()),
        Err(InvalidMessage::NotGranted(grant.receive().id()))
    );

    let other = small_pool(1).grant().unwrap();
    let id = other.id();
    assert_eq!(
        camera_side.add_grant(other),
        Err(InvalidMessage::OtherPool {
            current: pool.id(),
            grant: id
        })
    );
    assert!(camera_side.begin().is_err());
}

#[test]
fn grants_are_accepted_in_any_order_but_only_once() {
    let pool = small_pool(3);
    let camera_side = connect(&pool);
    let grants = [(); 3].map(|()| send_grant(pool.grant().unwrap()));
    for at in [2, 0, 1] {
        camera_side.add_grant(grants[at].receive()).unwrap();
    }
    let leases = [31, 32, 33].map(|group| {
        let filled = fill(&camera_side, group, &[Camera1, Camera3]);
        (group, pool.accept(filled).unwrap())
    });
    for (group, lease) in &leases {
        assert_holds(lease, *group);
    }
    for grant in &grants {
        assert_eq!(
            camera_side.add_grant(grant.receive()),
            Err(InvalidMessage::NotGranted(grant.receive().id()))
        );
    }
}

#[test]
fn a_new_camera_process_refuses_the_grants_of_the_previous_one() {
    let pool = small_pool(3);
    let first = connect(&pool);
    let [used, unused] = [(); 2].map(|()| send_grant(pool.grant().unwrap()));
    first.add_grant(used.receive()).unwrap();
    let kept = pool.accept(fill(&first, 7, &[Camera1, Camera3])).unwrap();
    drop(first);
    pool.reclaim_granted();

    let second = connect(&pool);
    for old in [used, unused] {
        assert_eq!(
            second.add_grant(old.receive()),
            Err(InvalidMessage::NotGranted(old.receive().id()))
        );
    }
    assert!(matches!(second.begin(), Err(BeginError::NoGrantedSlot)));
    for group in [8, 9] {
        second.add_grant(pool.grant().unwrap()).unwrap();
        let next = pool
            .accept(fill(&second, group, &[Camera1, Camera3]))
            .unwrap();
        assert_holds(&next, group);
    }
    assert_holds(&kept, 7);
}

#[test]
fn a_handover_that_nobody_read_cannot_be_used_later() {
    let pool = small_pool(1);
    let outdated = |socket: &UnixStream| {
        matches!(
            CameraPool::receive_from(socket),
            Err(ReceiveError::Outdated)
        )
    };
    // The first process ends before it reads anything, and its slot is unused.
    let (to_first, first) = UnixStream::pair().unwrap();
    pool.send_to(&to_first).unwrap();
    let unused = send_grant(pool.grant().unwrap());
    pool.reclaim_granted();

    // So does the second one, but the third uses the same sockets.
    let (to_later, later) = UnixStream::pair().unwrap();
    pool.send_to(&to_later).unwrap();
    pool.send_to(&to_later).unwrap();
    assert!(outdated(&later));
    let third = CameraPool::receive_from(&later).unwrap();
    let used = send_grant(pool.grant().unwrap());
    third.add_grant(used.receive()).unwrap();
    let kept = pool.accept(fill(&third, 7, &[Camera1])).unwrap();
    drop(third);

    assert!(outdated(&first));
    pool.send_to(&to_later).unwrap();
    let fourth = CameraPool::receive_from(&later).unwrap();
    for old in [unused, used] {
        assert!(fourth.add_grant(old.receive()).is_err());
    }
    assert_holds(&kept, 7);
}

#[test]
fn a_grant_from_before_every_handover_is_void() {
    let pool = small_pool(1);
    let early = send_grant(pool.grant().unwrap());
    pool.reclaim_granted();
    let camera_side = connect(&pool);
    assert_eq!(
        camera_side.add_grant(early.receive()),
        Err(InvalidMessage::NotGranted(early.receive().id()))
    );
}

#[test]
fn a_failed_handover_costs_nothing() {
    let pool = small_pool(1);
    let (recorder, camera) = UnixStream::pair().unwrap();
    drop(camera);
    assert!(matches!(pool.send_to(&recorder), Err(SendError::Io(_))));
    let camera_side = connect(&pool);
    camera_side.add_grant(pool.grant().unwrap()).unwrap();
    let lease = pool.accept(fill(&camera_side, 2, &[Camera1])).unwrap();
    assert_holds(&lease, 2);
}

#[test]
fn a_pool_with_granted_slots_is_not_sent() {
    let pool = small_pool(4);
    let first = connect(&pool);
    while let Some(grant) = pool.grant() {
        first.add_grant(grant).unwrap();
    }
    let _kept = pool.accept(fill(&first, 5, &[Camera1])).unwrap();
    drop(first);

    let (recorder, camera) = UnixStream::pair().unwrap();
    assert_eq!(
        pool.send_to(&recorder).unwrap_err().to_string(),
        "cannot give the image slots to a camera process: 3 of them are still granted"
    );
    camera.set_nonblocking(true).unwrap();
    assert!(matches!(
        CameraPool::receive_from(&camera),
        Err(ReceiveError::Io(error)) if error.kind() == ErrorKind::WouldBlock
    ));

    pool.reclaim_granted();
    let second = connect(&pool);
    let granted = std::iter::from_fn(|| pool.grant())
        .map(|grant| second.add_grant(grant).unwrap())
        .count();
    assert_eq!(granted, 3);
}

#[test]
fn a_grant_issued_while_the_pool_is_on_its_way_is_valid() {
    let pool = small_pool(1);
    let (recorder, camera) = UnixStream::pair().unwrap();
    pool.send_to(&recorder).unwrap();
    let grant = pool.grant().unwrap();
    let camera_side = CameraPool::receive_from(&camera).unwrap();
    camera_side.add_grant(grant).unwrap();
    let lease = pool.accept(fill(&camera_side, 4, &[Camera1])).unwrap();
    assert_holds(&lease, 4);
}

#[test]
fn an_image_that_was_not_written_completely_is_not_offered() {
    let pool = small_pool(1);
    let camera_side = connect(&pool);
    camera_side.add_grant(pool.grant().unwrap()).unwrap();
    drop(
        pool.accept(fill(&camera_side, 1, &[Camera1, Camera3]))
            .unwrap(),
    );
    camera_side.add_grant(pool.grant().unwrap()).unwrap();

    let slot = camera_side.begin().unwrap();
    let [first, third] = [Camera1, Camera3].map(|camera| slot.image(camera).unwrap());
    assert_eq!(
        first.fill(&[0; 125]),
        Err(WrongImageSize {
            camera: Camera1,
            expected_bytes: 126,
            actual_bytes: 125
        })
    );
    third.fill(&[0; 90]).unwrap();
    let lease = pool.accept(slot.finish()).unwrap();
    assert_eq!(lease.cameras(), &BTreeSet::from([Camera3]));
    assert!(lease.image(Camera1).is_none());
}

/// No thread sees whether the others are ready, so a part that is left out must
/// not go unnoticed.
#[test]
fn an_image_is_complete_with_the_last_of_its_parts() {
    let shapes = [(Camera2, 1201, 2001, Mono8), (Camera4, 901, 700, Mono12)];
    let pool = allocate(layout(&shapes), 1).unwrap();
    let camera_side = connect(&pool);
    camera_side.add_grant(pool.grant().unwrap()).unwrap();
    let slot = camera_side.begin().unwrap();
    let [large, small] = [Camera2, Camera4].map(|camera| slot.image(camera).unwrap());
    assert!(slot.image(Camera1).is_none());
    assert_eq!([large.shape().parts(), small.shape().parts()], [3, 2]);
    let copy = |image: &ImageWriter<'_>, parts: &[usize]| {
        let source = delivered(7, image.camera(), image.shape());
        for &part in parts {
            image.fill_part(part, &source).unwrap();
        }
    };
    thread::scope(|scope| {
        scope.spawn(|| copy(&large, &[2, 0, 2]));
        scope.spawn(|| copy(&small, &[1, 0]));
    });
    assert_eq!(
        [&large, &small].map(ImageWriter::is_complete),
        [false, true]
    );
    // There is no such part.
    copy(&large, &[3]);
    assert!(!large.is_complete());
    copy(&large, &[1]);
    assert!(large.is_complete());
    assert_holds(&pool.accept(slot.finish()).unwrap(), 7);
}

#[test]
fn an_abandoned_slot_is_filled_again() {
    let pool = small_pool(1);
    let camera_side = connect(&pool);
    camera_side.add_grant(pool.grant().unwrap()).unwrap();
    drop(camera_side.begin().unwrap());
    let lease = pool.accept(fill(&camera_side, 3, &[Camera3])).unwrap();
    assert_holds(&lease, 3);
}

#[test]
fn leases_outlive_a_changed_layout() {
    let old = small_pool(2);
    let camera_side = connect(&old);
    camera_side.add_grant(old.grant().unwrap()).unwrap();
    let stale = old.grant().unwrap();
    let kept = old
        .accept(fill(&camera_side, 77, &[Camera1, Camera3]))
        .unwrap();
    drop(camera_side);

    let FreeError::ImagesInUse(old) = old.free().unwrap_err() else {
        panic!("the lease was ignored");
    };
    let new = allocate(layout(&[(Camera1, 50, 40, Mono12)]), 2).unwrap();
    assert_ne!(new.id(), old.id());
    drop(old);

    let camera_side = connect(&new);
    assert!(camera_side.add_grant(stale).is_err());
    camera_side.add_grant(new.grant().unwrap()).unwrap();
    let lease = new.accept(fill(&camera_side, 78, &[Camera1])).unwrap();
    assert_holds(&kept, 77);
    assert_holds(&lease, 78);

    drop(lease);
    assert!(new.free().is_ok());
    assert_holds(&kept, 77);
}

#[test]
fn a_pool_without_retained_slots_can_be_freed_at_once() {
    // The moment between the end of a lease on another thread and the next step
    // of this one is short, hence the many attempts.
    let (sender, receiver) = mpsc::channel::<ImageLease>();
    let writer = thread::spawn(move || receiver.into_iter().for_each(drop));
    let failures = (0..5000)
        .filter(|_| {
            let pool = small_pool(1);
            let camera_side = connect(&pool);
            camera_side.add_grant(pool.grant().unwrap()).unwrap();
            let lease = pool.accept(fill(&camera_side, 1, &[])).unwrap();
            sender.send(lease).unwrap();
            for looks in 0.. {
                if pool.usage().retained == 0 {
                    break;
                }
                // Looking without a pause finds the moment more often, but on a
                // busy machine the other thread may need this processor.
                if looks > 1000 {
                    thread::yield_now();
                }
            }
            pool.free().is_err()
        })
        .count();
    drop(sender);
    writer.join().unwrap();
    assert_eq!(failures, 0);
}

#[test]
fn a_stalled_writer_exhausts_the_pool_without_losing_an_image() {
    let pool = small_pool(4);
    let camera_side = connect(&pool);
    let mut stalled = Vec::new();
    let refused = (0..10).find(|&group| {
        while let Some(grant) = pool.grant() {
            camera_side.add_grant(grant).unwrap();
        }
        if camera_side.begin().is_err() {
            return true;
        }
        let lease = pool.accept(fill(&camera_side, group, &[Camera1, Camera3]));
        stalled.push((group, lease.unwrap()));
        false
    });
    assert_eq!(refused, Some(4));
    for (group, lease) in &stalled {
        assert_holds(lease, *group);
    }
    assert_eq!(
        camera_side.begin().unwrap_err().to_string(),
        "no granted image slot is available"
    );
}

#[test]
fn leases_are_read_and_released_while_the_capture_continues() {
    const GROUPS: u64 = 2000;
    let pool = small_pool(6);
    let camera_side = connect(&pool);
    thread::scope(|scope| {
        let (sender, receiver) = mpsc::channel::<(u64, ImageLease)>();
        let receiver = std::sync::Arc::new(std::sync::Mutex::new(receiver));
        for _ in 0..3 {
            let receiver = std::sync::Arc::clone(&receiver);
            scope.spawn(move || {
                loop {
                    let next = receiver.lock().unwrap().recv();
                    let Ok((group, lease)) = next else { break };
                    assert_holds(&lease, group);
                }
            });
        }
        // If all readers fail, sending fails as well instead of waiting for them.
        drop(receiver);
        let mut group = 0;
        while group < GROUPS {
            while let Some(grant) = pool.grant() {
                camera_side.add_grant(grant).unwrap();
            }
            if pool.usage().granted == 0 {
                thread::yield_now();
                continue;
            }
            let lease = pool
                .accept(fill(&camera_side, group, &[Camera1, Camera3]))
                .unwrap();
            sender.send((group, lease)).unwrap();
            group += 1;
        }
    });
    let usage = pool.usage();
    assert_eq!((usage.retained, usage.free + usage.granted), (0, 6));
}

#[test]
fn memory_that_is_not_available_is_never_requested() {
    let layout = layout(&[(Camera2, 2448, 2048, Mono8)]);
    let slot_bytes = layout.slot_bytes() as u64;
    let slots = std::num::NonZeroU32::MAX;
    let required = slot_bytes * u64::from(slots.get());
    let error = ImagePool::allocate(layout.clone(), slots, required - 1).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "cannot reserve image memory ({required} B required, {} B available)",
            required - 1
        )
    );

    // Two slots fit exactly.
    let pool = ImagePool::allocate(layout, 2.try_into().unwrap(), 2 * slot_bytes).unwrap();
    assert_eq!(pool.bytes(), 2 * slot_bytes);
    assert_eq!(pool.resident_bytes().unwrap(), pool.bytes());
    assert_eq!(
        pool.usage(),
        Usage {
            free: 2,
            granted: 0,
            retained: 0
        }
    );
    // Either is fine, depending on the limit of the machine.
    assert!(matches!(
        pool.page_residence(),
        PageResidence::Locked | PageResidence::Present
    ));
}

#[test]
fn an_impossible_reservation_reports_the_cause() {
    // More than the address space of a process, but countable.
    let layout = layout(&[(Camera1, 1 << 31, 1 << 11, Mono8)]);
    let slots = 1_u32 << 20;
    let error = ImagePool::allocate(layout, slots.try_into().unwrap(), u64::MAX).unwrap_err();
    assert!(matches!(&error, AllocateError::System { .. }), "{error:?}");
    assert!(error.source().is_some());
    assert_eq!(
        error.to_string(),
        "cannot reserve 4611686018427387904 B of image memory"
    );
}

#[test]
fn anything_but_a_pool_is_refused() {
    let receive = |send: &dyn Fn(UnixStream)| {
        let (recorder, camera) = UnixStream::pair().unwrap();
        send(recorder);
        CameraPool::receive_from(&camera).unwrap_err()
    };
    assert!(matches!(
        receive(&|mut socket| socket.write_all(&[7; 200]).unwrap()),
        ReceiveError::NotAPool
    ));
    assert!(matches!(
        receive(&drop),
        ReceiveError::Io(error) if error.kind() == ErrorKind::UnexpectedEof
    ));
}
