//! Segments of every kind. The file must hold exactly the images that arrived,
//! and the reader of recordings must find nothing wrong with it.

use std::sync::Arc;

use cam_recorder_events::{DeviceNanos, Validity};
use cam_recorder_model::{CameraName, PixelFormat};
use cam_recorder_recording::{Impact, Recording};
use cam_recorder_segments::{DamageKind, SegmentOutcome};
use proptest::prelude::*;

use super::{
    contents::assert_images,
    rig::{Delivered, Rig, Setup, damage, first_frame_id},
};
use crate::{Publication, probe::Production};

#[derive(Clone, Debug)]
struct Session {
    setup: Setup,
    /// What each camera makes of each Frame Trigger after the request.
    deliveries: Vec<Vec<Delivered>>,
    /// The capture is stopped before this group.
    stopped: Option<usize>,
    /// A fault that is found after the segment was written.
    late_fault: bool,
}

fn delivered() -> impl Strategy<Value = Delivered> {
    let kind = prop::sample::select(vec![
        DamageKind::Dropped,
        DamageKind::Corrupt,
        DamageKind::Incomplete,
        DamageKind::FailedBuffer,
    ]);
    let time = prop::option::of(Just(DeviceNanos(0)));
    prop_oneof![
        12 => Just(Delivered::Image),
        1 => kind.clone().prop_map(|kind| Delivered::Lost(damage(kind))),
        1 => (kind.clone(), time).prop_map(|(kind, time)| Delivered::Untimed(damage(kind), time)),
        1 => kind.prop_map(|kind| Delivered::Unknown(damage(kind))),
        1 => Just(Delivered::Nothing),
    ]
}

fn session() -> impl Strategy<Value = Session> {
    let all = [
        CameraName::Camera1,
        CameraName::Camera2,
        CameraName::Camera3,
        CameraName::Camera4,
    ];
    let cameras = prop::sample::subsequence(all.to_vec(), 2..=4).prop_flat_map(|names| {
        let sizes = prop::collection::vec((1..4_u64, 1..90_u64), names.len());
        sizes.prop_map(move |sizes| {
            let cameras = names.iter().zip(sizes);
            let cameras = cameras.map(|(&name, (w, h))| (name, 16 * w, 4 * h));
            cameras.collect::<Vec<_>>()
        })
    });
    let format = prop::sample::select(PixelFormat::ALL.to_vec());
    let numbers = (0..4_u32, 1..6_u32, 0..=9_u8);
    (cameras, format, numbers).prop_flat_map(|(cameras, format, (pre, post, level))| {
        let group = prop::collection::vec(delivered(), cameras.len());
        let setup = Setup {
            cameras,
            format,
            pre,
            post,
            capacity: 1,
            level,
        };
        (
            prop::collection::vec(group, post as usize),
            prop::option::weighted(0.2, 0..post as usize),
            prop::bool::weighted(0.2),
        )
            .prop_map(move |(deliveries, stopped, late_fault)| Session {
                setup: setup.clone(),
                deliveries,
                stopped,
                late_fault,
            })
    })
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 96,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn every_segment_is_stored_as_it_was_captured(session in session()) {
        let Session { setup, deliveries, stopped, late_fault } = session;
        let place = |camera| setup.cameras.iter().position(|(name, ..)| *name == camera).unwrap();
        let mut rig = Rig::new(setup.clone());
        rig.arm();
        let reservation = rig.trigger();
        for (index, group) in deliveries.iter().enumerate() {
            if stopped == Some(index) {
                rig.stop_capture();
                break;
            }
            rig.group(|camera| group[place(camera)].clone());
            if group.iter().any(|delivered| matches!(delivered, Delivered::Nothing)) {
                rig.end();
                break;
            }
        }

        let handoff = rig.selector.hand_over().unwrap();
        let outcome = &handoff.provisional_outcome;
        let is_whole = !matches!(outcome, SegmentOutcome::Incomplete { .. });
        let is_valid = outcome.is_valid() && !late_fault;
        // The frame number tells the group, and that tells the samples.
        let cameras = handoff.segment.cameras().iter().zip(&setup.cameras);
        let images: Vec<Vec<_>> = cameras
            .map(|(camera, &(name, ..))| {
                let images = camera.frames.iter().flatten();
                images.map(|frame| frame.frame_id - first_frame_id(name)).collect()
            })
            .collect();
        let publication = if late_fault {
            let (slot, written) = rig.write(reservation, handoff);
            rig.fault("found out late", 0);
            rig.publish(slot, Ok(written))
        } else {
            rig.store_handoff(reservation, handoff, Arc::new(Production))
        };
        let path = match &publication {
            Publication::Complete(event) => {
                prop_assert!(is_whole);
                prop_assert_eq!(event.validity == Validity::Valid, is_valid);
                &event.path
            }
            Publication::Incomplete(event) => {
                prop_assert!(!is_whole);
                &event.path
            }
            Publication::Failed(failure, _) => panic!("{}", failure.error),
        };
        let recording = Recording::open(path.as_ref()).unwrap();
        for finding in recording.findings().iter() {
            // It says so if something else than a frame was lost.
            let is_expected = !is_valid
                && finding.impact == Impact::Note
                && finding.problem.starts_with("Frame positions are unknown");
            prop_assert!(is_expected, "{:?}", finding);
        }
        for (&(camera, ..), images) in setup.cameras.iter().zip(&images) {
            assert_images(&recording, camera, images, setup.format);
        }
        prop_assert_eq!(rig.files().len(), 1);
        prop_assert_eq!(rig.retained(), 0);
    }
}
