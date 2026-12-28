//! A temporary sensor preview has a different layout from the recording.
//! Reuse the same bounded allocator as Apply and Restore, never two pools.

use super::{ActivePool, Controller, PoolUse, pool};
use cam_recorder_camera_protocol::Opened;
use cam_recorder_config::{AppliedSession, RequestedSession};
use cam_recorder_images::ImagePool;

impl Controller {
    pub(in crate::record) fn begin_return(
        &mut self,
        requested: &RequestedSession,
        applied: &AppliedSession,
        opened: &Opened,
        retired: ImagePool,
        player: bool,
    ) -> Result<(), String> {
        let active = self
            .0
            .as_mut()
            .ok_or("Missing controller for the sensor preview.")?;
        if active.spare.is_some() {
            return Err("A second image pool was returned after the sensor preview.".into());
        }
        active.allocator.start(
            requested,
            applied,
            opened,
            Some(retired),
            PoolUse::Recording {
                player_running: player,
            },
        )
    }

    pub(in crate::record) fn poll_return(&mut self) -> Option<Result<ImagePool, String>> {
        let active = self.0.as_mut().expect("began returning the preview pool");
        Some(match active.allocator.poll()? {
            Ok(images) => {
                active.pool = ActivePool::from(&images);
                Ok(images)
            }
            Err(pool::Failure::Refused(reason) | pool::Failure::Fatal(reason)) => Err(reason),
        })
    }
}
