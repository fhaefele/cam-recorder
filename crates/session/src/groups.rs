//! Groups of the camera process as the selector takes them.

mod delivery;

use std::{
    collections::{BTreeMap, VecDeque},
    time::Duration,
};

use cam_recorder_camera_protocol::{FailedImage, Frame, ImageStatus};
use cam_recorder_camera_supervisor::Group;
use cam_recorder_events::{
    CameraTimings, DeviceNanos, FrameSource, FrameStatus, HostNanos, ObservedLoss,
};
use cam_recorder_model::CameraName;
use cam_recorder_segments::{
    Damage, DamageKind, FailedFrame, Frame as GoodFrame, Group as SelectedGroup,
};
use cam_recorder_timing::{CameraCadence, CaptureId, TRANSFER_CLOCK};
use cam_recorder_writer::CapturedImage;

use crate::plan::Cameras;

/// What the images of an acquisition were like until now.
pub(crate) struct Deliveries {
    cadences: Vec<CameraCadence>,
    pub recent: delivery::Window,
    warned_about_lag: bool,
    /// The last known number of each camera.
    pub numbers: Vec<Option<u64>>,
    /// Images of each camera, with those that cannot be used.
    pub counts: Vec<u64>,
    /// Images of each camera that cannot be used or did not come.
    pub losses: Vec<u64>,
    /// Images that the driver lost, as the last frame of each camera tells.
    pub discarded: Vec<u64>,
    /// Those of them that a gap in the numbers of the images has shown.
    pub gaps: Vec<u64>,
    times: ReceiveTimes,
    /// When the program had the last image of the newest group, or later.
    pub last_received: HostNanos,
}

impl Deliveries {
    pub fn new(cameras: &Cameras) -> Self {
        let count = cameras.ids.len();
        let cadence = |_| CameraCadence::new(cameras.rate, cameras.deadline);
        Self {
            cadences: (0..count).map(cadence).collect(),
            recent: delivery::Window::new(cameras.rate.period_ns() as u64),
            warned_about_lag: false,
            numbers: vec![None; count],
            counts: vec![0; count],
            losses: vec![0; count],
            discarded: vec![0; count],
            gaps: vec![0; count],
            times: ReceiveTimes::default(),
            last_received: HostNanos(0),
        }
    }

    /// Counts a group and gives its frames to the selector.
    pub fn take(
        &mut self,
        cameras: &Cameras,
        capture: CaptureId,
        group: &Group,
    ) -> SelectedGroup<CapturedImage> {
        let arrived = HostNanos(group.arrived.0);
        let mut newest = None;
        let mut frames = Vec::with_capacity(cameras.names.len());
        for (index, &name) in cameras.names.iter().enumerate() {
            let frame = group.frames.get(&name).unwrap_or(&Frame::Missing);
            let facts = match frame {
                Frame::Delivered(facts) => facts,
                Frame::Missing => {
                    frames.push(None);
                    continue;
                }
                Frame::Failed(image) => {
                    // Nobody has read the clock for it.
                    newest = Some(arrived);
                    frames.push(Some(Err(self.failed(index, image))));
                    continue;
                }
            };
            let received = HostNanos(facts.received.0);
            let transferred = Some(DeviceNanos(facts.transferred_ns));
            let transferred = transferred.filter(|&DeviceNanos(time)| time > 0);
            self.counts[index] += 1;
            self.losses[index] += facts.missing_before;
            self.gaps[index] += facts.missing_before;
            self.discarded[index] = facts.lost;
            self.numbers[index] = Some(facts.number);
            self.cadences[index].observe(facts.number, transferred, received);
            newest = newest.max(Some(received));
            let frame = match group.images.camera_image(name) {
                Some(image) => Ok(GoodFrame {
                    frame_id: facts.number,
                    timestamp_ns: transferred,
                    received_ns: received,
                    image: CapturedImage {
                        image,
                        acquisition_latency_ns: u64::try_from(facts.waited.as_nanos())
                            .unwrap_or(u64::MAX),
                    },
                }),
                None => Err(FailedFrame {
                    frame_id: Some(facts.number),
                    timestamp_ns: transferred,
                    received_ns: Some(received),
                    damage: Damage {
                        kind: DamageKind::FailedBuffer,
                        error_code: None,
                        error_description: Some("the image is missing in its slot".into()),
                    },
                }),
            };
            frames.push(Some(frame));
        }
        self.complete(newest.unwrap_or(arrived));
        SelectedGroup { capture, frames }
    }

    /// The same for images that cannot be used and were in no group.
    pub fn take_failed(
        &mut self,
        cameras: &Cameras,
        capture: CaptureId,
        images: &BTreeMap<CameraName, &FailedImage>,
        now: HostNanos,
    ) -> SelectedGroup<CapturedImage> {
        let names = cameras.names.iter().enumerate();
        let frames = names.map(|(index, name)| {
            let image = images.get(name)?;
            Some(Err(self.failed(index, image)))
        });
        let frames = frames.collect();
        self.complete(now);
        SelectedGroup { capture, frames }
    }

    fn failed(&mut self, camera: usize, image: &FailedImage) -> FailedFrame {
        self.counts[camera] += 1;
        self.losses[camera] += 1;
        self.numbers[camera] = image.number.or(self.numbers[camera]);
        failed(image)
    }

    fn complete(&mut self, received: HostNanos) {
        self.last_received = received;
        self.times.push(received);
    }

    /// The number of groups that were complete before this time. A fault that began after it
    /// concerns none of them.
    pub fn groups_before(&self, time: HostNanos) -> u64 {
        self.times.before(time)
    }

    /// Nobody will ask about an earlier time any more.
    pub fn forget_before(&mut self, time: HostNanos) {
        self.times.forget(time);
    }

    pub fn timings(&self, cameras: &Cameras) -> CameraTimings {
        let timings = self.cadences.iter();
        let mut timings = cameras
            .by_id(timings.map(|cadence| cadence.statistics().to_frame_timing(TRANSFER_CLOCK)));
        // A frame that cannot be used has no time, but it was observed.
        for (id, &count) in cameras.ids.iter().zip(&self.counts) {
            if let Some(timing) = timings.get_mut(id) {
                timing.observed_frames = count;
            }
        }
        timings
    }

    /// Report once per acquisition even if every camera falls behind.
    pub fn new_receipt_lag(&mut self) -> Option<Duration> {
        if self.warned_about_lag {
            return None;
        }
        let growth = self
            .cadences
            .iter()
            .find_map(CameraCadence::receipt_lag_growth)?;
        self.warned_about_lag = true;
        Some(growth)
    }
}

/// The images that a group shows to be lost. Ask before [`Deliveries`] takes the group.
///
/// What was lost before the first image of a camera is a fault of its own.
pub(crate) fn losses(
    cameras: &Cameras,
    before: &Deliveries,
    frames: &BTreeMap<CameraName, Frame>,
) -> Vec<ObservedLoss> {
    let names = cameras.names.iter().enumerate();
    let losses = names.filter_map(|(index, name)| {
        let (frame_id, status, error_code, description) = match frames.get(name)? {
            Frame::Failed(image) => {
                let FailedFrame { damage, .. } = failed(image);
                let status = FrameStatus::from(damage.kind);
                (
                    image.number,
                    status,
                    damage.error_code,
                    damage.error_description,
                )
            }
            Frame::Delivered(facts) if facts.missing_before > 0 => {
                before.numbers[index]?;
                let missing = format!("images lost before this one: {}", facts.missing_before);
                (
                    Some(facts.number),
                    FrameStatus::Dropped,
                    None,
                    Some(missing),
                )
            }
            Frame::Delivered(_) | Frame::Missing => return None,
        };
        Some(ObservedLoss {
            camera_id: cameras.ids[index].clone(),
            frame_id,
            timestamp_ns: None,
            status,
            source: FrameSource::FramegrabberSdk,
            error_code,
            error_description: description,
        })
    });
    losses.collect()
}

fn failed(image: &FailedImage) -> FailedFrame {
    FailedFrame {
        frame_id: image.number,
        timestamp_ns: None,
        received_ns: None,
        damage: Damage {
            kind: match image.status {
                ImageStatus::Corrupt => DamageKind::Corrupt,
                ImageStatus::Incomplete => DamageKind::Incomplete,
                ImageStatus::FailedBuffer => DamageKind::FailedBuffer,
            },
            error_code: image.error_code.map(i64::from),
            error_description: Some(image.error.to_string()),
        },
    }
}

/// When the groups of an acquisition were complete.
#[derive(Default)]
struct ReceiveTimes {
    /// The groups that are not in `recent` any more.
    passed: u64,
    recent: VecDeque<HostNanos>,
}

impl ReceiveTimes {
    fn push(&mut self, time: HostNanos) {
        self.recent.push_back(time);
    }

    fn before(&self, time: HostNanos) -> u64 {
        let recent = self.recent.iter().take_while(|&&one| one < time);
        self.passed + recent.count() as u64
    }

    fn forget(&mut self, time: HostNanos) {
        while self.recent.front().is_some_and(|&one| one < time) {
            self.recent.pop_front();
            self.passed += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_are_counted_until_a_time() {
        let mut times = ReceiveTimes::default();
        for time in [10, 20, 30, 40] {
            times.push(HostNanos(time));
        }
        let before = |times: &ReceiveTimes| [5, 20, 21, 99].map(|at| times.before(HostNanos(at)));
        assert_eq!(before(&times), [0, 1, 2, 4]);
        times.forget(HostNanos(20));
        assert_eq!(before(&times), [1, 1, 2, 4]);
    }
}
