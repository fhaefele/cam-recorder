//! Every image that the cameras made is somewhere, whatever happens to a capture.

use std::{
    collections::BTreeMap,
    thread,
    time::{Duration, Instant},
};

use cam_recorder_camera_protocol::{
    CaptureEnd, CaptureFault, Frame, FromCameras, StartCapture, StopCapture, ToCameras,
};
use cam_recorder_camera_simulation::{FIRST_PULSE_COUNT, Incident, Script};
use cam_recorder_images::{ImageLease, ImagePool};
use cam_recorder_model::CameraName::{self, Camera1, Camera2, Camera3};
use proptest::prelude::*;

use crate::{
    counts::take_seven,
    recorder::{Recorder, accept},
    support::{START, request},
};

fn incident() -> impl Strategy<Value = Incident> {
    let camera = prop::sample::select(vec![Camera1, Camera2, Camera3]);
    (camera, 8..15_u64, 0..7).prop_map(|(camera, pulse, kind)| match kind {
        0 => Incident::SkippedPulse { camera, pulse },
        1 => Incident::LostImage { camera, pulse },
        2 => Incident::LateImage {
            camera,
            pulse,
            by: Duration::from_millis(5),
        },
        3 => Incident::Silent {
            camera,
            from_pulse: pulse,
        },
        4 => Incident::ShortImage { camera, pulse },
        5 => Incident::CorruptImage { camera, pulse },
        _ => Incident::LostAfterStop { camera },
    })
}

/// How many images `camera` made for the first `pulses` pulses, with the ones that the
/// driver lost.
fn made(incidents: &[Incident], camera: CameraName, pulses: u64) -> u64 {
    let answered = |&pulse: &u64| {
        !incidents.iter().any(|incident| match *incident {
            Incident::SkippedPulse {
                camera: at,
                pulse: skipped,
            } => (at, skipped) == (camera, pulse),
            Incident::Silent {
                camera: at,
                from_pulse,
            } => at == camera && from_pulse <= pulse,
            _ => false,
        })
    };
    let after_stop = Incident::LostAfterStop { camera };
    let after_stop = incidents.iter().filter(|&incident| *incident == after_stop);
    ((1..=pulses).filter(answered).count() + after_stop.count()) as u64
}

/// What the recorder learned about the images of each camera.
#[derive(Debug, Default)]
struct Seen {
    delivered: BTreeMap<CameraName, u64>,
    /// In groups.
    failed: Vec<(CameraName, Option<u64>)>,
    fault: Option<CaptureFault>,
    /// Slots that the recorder does not give back.
    held: Vec<ImageLease>,
    end: Option<CaptureEnd>,
}

impl Seen {
    fn add(
        &mut self,
        recorder: &mut Recorder,
        pool: &ImagePool,
        hold: usize,
        message: FromCameras,
    ) {
        match message {
            FromCameras::Group(_, group) => {
                let (group, images) = accept(pool, group);
                for (camera, frame) in group.frames {
                    match frame {
                        Frame::Delivered(_) => *self.delivered.entry(camera).or_default() += 1,
                        Frame::Failed(image) => self.failed.push((camera, image.number)),
                        Frame::Missing => {}
                    }
                }
                if self.held.len() < hold {
                    self.held.push(images);
                } else {
                    drop(images);
                    recorder.grant(pool);
                }
            }
            FromCameras::Fault(_, fault) => assert!(self.fault.replace(fault).is_none()),
            FromCameras::Stopped(_, end) => self.end = Some(end.unwrap()),
            FromCameras::Counters(..) | FromCameras::Pulses(..) | FromCameras::LinkErrors(..) => {}
            other => panic!("unexpected {other:?}"),
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 40,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn every_image_is_in_a_group_or_a_fault_or_a_count(
        cameras in 2..=3_usize,
        hold in 0..=6_usize,
        incidents in prop::collection::vec(incident(), 0..5),
        running_ms in 0..120_u64,
        limit_ms in prop::sample::select(vec![10, 500_u64]),
    ) {
        let mut recorder = Recorder::start(Script {
            incidents: incidents.clone(),
            ..Script::default()
        });
        let request = request(cameras);
        let start = StartCapture { group_limit: Duration::from_millis(40), ..START };
        let pool = recorder.capture(&request, 6, start);
        // An incident before this can be an error of the start.
        take_seven(&mut recorder, &pool);
        recorder.grant(&pool);
        let mut seen = Seen::default();
        seen.delivered.extend(request.cameras.keys().map(|&camera| (camera, 7)));
        // The end is random as well, in the middle of whatever the capture does.
        let running = Instant::now();
        while running.elapsed() < Duration::from_millis(running_ms) {
            for message in recorder.until_now() {
                seen.add(&mut recorder, &pool, hold, message);
            }
            thread::sleep(Duration::from_millis(1));
        }
        let limit = Duration::from_millis(limit_ms);
        recorder.send(ToCameras::Stop(StopCapture { limit }));
        while seen.end.is_none() {
            let message = recorder.next();
            seen.add(&mut recorder, &pool, hold, message);
        }

        let end = seen.end.as_ref().unwrap();
        let later = &end.boundaries.later;
        prop_assert!(end.boundaries.is_complete);
        let count = later.pulse_count.clone().unwrap() as u16;
        let pulses = count.wrapping_sub(FIRST_PULSE_COUNT as u16).into();
        let in_fault: Vec<_> = seen.fault.iter().flat_map(CaptureFault::images)
            .map(|(camera, image)| (camera, image.number)).collect();
        prop_assert!(seen.failed.iter().all(|image| in_fault.contains(image)), "{seen:?}");
        for &camera in request.cameras.keys() {
            let counted = &later.cameras[&camera];
            let delivered = seen.delivered.get(&camera).copied().unwrap_or_default();
            let failed = in_fault.iter().filter(|(of, _)| *of == camera).count() as u64;
            prop_assert_eq!(delivered + failed, counted.received, "{:?}", seen);
            let known = counted.received
                + counted.queued.clone().unwrap() + end.lost[&camera].clone().unwrap();
            prop_assert_eq!(known, made(&incidents, camera, pulses), "{} {:?}", camera, seen);
        }
    }
}
