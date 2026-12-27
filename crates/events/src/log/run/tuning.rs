//! A planned restart drains every recording. A fault still has to go through
//! recovery, even when it happens during the final checks for Apply.

use super::{Cameras, Conflict, Recording, Recovery, Run, Settings, agree, fits, has_stopped};
use crate::{
    AcquisitionStopped, ConfigurationApplied, Startup, TuningLocked, TuningRestarting,
    TuningRoiContext,
};
use cam_recorder_model::{CameraName, ReadoutRegion};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

#[derive(Default)]
pub(super) struct Tuning {
    phase: Phase,
    /// Compare the next startup with the last announced settings, including
    /// on Lock when the revision does not change. Retain no settings trees.
    snapshot: Option<Snapshot>,
    /// A release counts once per recording, after a result.
    released: usize,
    /// The last slot was freed but its report still claimed outstanding work.
    release_conflict: bool,
    clean_stop: bool,
    /// Older logs can repeat hardware reports. In explicit sessions the
    /// acquisition must identify exactly one readout for Player alignment.
    hardware_reports: u8,
}

#[derive(Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Initial,
    /// Earlier version 2 logs have no lines for individual camera restarts.
    Legacy,
    Locked,
    Drained,
    Restarting(Restart),
    Applied,
    Started(Restart),
    Hardware(Restart),
    Confirmed,
    /// The cameras are running with a temporary readout, never for recording.
    Preview,
    /// A refusal before camera use permits another attempt under the same marker.
    Refused(Restart),
    /// Camera use during a failed attempt requires a stop and a new marker.
    Failed,
}

/// Only an unchanged restart can discard the history accumulated while
/// editing. Apply, restoration and a failed Lock all leave editing unlocked.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Restart {
    Unchanged,
    StayUnlocked,
    RoiContext,
}

impl Run {
    pub(super) fn unlock(&mut self, explicit: bool) -> Result<(), Conflict> {
        if !explicit {
            return self.tuning.legacy();
        }
        fits(
            matches!(self.tuning.phase, Phase::Initial | Phase::Locked)
                && self.cameras == Cameras::Running
                && self.tuning.hardware_reports <= 1
                && self.recovery == Recovery::None
                && self.tuning.drained(self.accepted.len()),
        )?;
        self.tuning.phase = Phase::Drained;
        Ok(())
    }

    pub(super) fn restart_for_tuning(&mut self, event: &TuningRestarting) -> Result<(), Conflict> {
        let safe = has_stopped(&event.stopped) && event.stopped.outstanding_segments == 0;
        let due = matches!(
            self.tuning.phase,
            Phase::Drained | Phase::Confirmed | Phase::Failed | Phase::Preview
        ) && self.cameras == Cameras::Stopped
            && self.tuning.clean_stop
            && self.tuning.drained(self.accepted.len())
            && self.recovery == Recovery::None
            && !self.is_recovering
            && self.troubles.first().is_none();
        let index = self.advance_acquisition(event.next_acquisition_index);
        // Neither the preview nor the acquisition restoring the committed
        // settings after a preview or a failed attempt can supply Lock history.
        let purpose = if matches!(self.tuning.phase, Phase::Failed | Phase::Preview) {
            Restart::StayUnlocked
        } else {
            Restart::Unchanged
        };
        self.tuning.phase = Phase::Restarting(purpose);
        self.tuning.clean_stop = false;
        index.and(fits(safe && due))
    }

    /// Legacy recorders also sent this as an informational event. With
    /// explicit restarts it takes the place of Startup for one acquisition.
    pub(super) fn roi_context(&mut self, context: &TuningRoiContext) -> Result<(), Conflict> {
        if matches!(self.tuning.phase, Phase::Initial | Phase::Legacy) {
            return self.tuning.legacy();
        }
        fits(
            self.tuning.phase == Phase::Restarting(Restart::Unchanged)
                && self.cameras == Cameras::FrontGpio,
        )?;
        let temporary = &context.temporary_configuration;
        let rate = temporary
            .get("hardware")
            .and_then(|hardware| hardware.get("frame_rate_hz"))
            .and_then(Value::as_f64);
        let same_group = self.settings.as_ref().is_some_and(|committed| {
            committed.frames.contains_key(&context.camera_id)
                && Settings::read(temporary).as_ref() == Some(committed)
        });
        let same_recording = self
            .tuning
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.preview_base == preview_base(temporary));
        agree(
            same_group
                && same_recording
                && selected_region(context)
                    .is_some_and(|region| region.x() == 0 && region.y() == 0)
                && rate.is_some_and(|hz| hz > 0.0 && (1e9 / hz).is_finite()),
            Conflict::Settings,
        )?;
        self.tuning.phase = Phase::Started(Restart::RoiContext);
        self.cameras = Cameras::Running;
        Ok(())
    }

    pub(super) fn lock(&mut self, locked: &TuningLocked) -> Result<(), Conflict> {
        let Some(frames) = locked.pre_trigger_frames else {
            return self.tuning.legacy();
        };
        fits(
            self.tuning.phase == Phase::Confirmed
                && self.has_history(frames)
                && self.recovery == Recovery::None
                && locked.capacity.outstanding_segments == 0,
        )?;
        self.tuning.phase = Phase::Locked;
        Ok(())
    }
}

impl Tuning {
    /// An implicit restart must never follow an explicit one, or vice versa.
    fn legacy(&mut self) -> Result<(), Conflict> {
        fits(matches!(self.phase, Phase::Initial | Phase::Legacy))?;
        self.phase = Phase::Legacy;
        Ok(())
    }

    pub fn unlocked(&self) -> bool {
        !matches!(self.phase, Phase::Initial | Phase::Legacy | Phase::Locked)
    }

    pub fn release(
        &mut self,
        recording: &mut Recording,
        accepted: usize,
        outstanding: u64,
    ) -> Result<(), Conflict> {
        fits(!self.unlocked())?;
        if recording.result.is_some() && !recording.released {
            recording.released = true;
            self.released += 1;
        }
        // A session only needs to prove the drain if it explicitly unlocks.
        self.release_conflict |= self.released == accepted && outstanding != 0;
        Ok(())
    }

    fn drained(&self, accepted: usize) -> bool {
        self.released == accepted && !self.release_conflict
    }

    pub fn allows_outstanding(&self, count: u64) -> bool {
        !self.unlocked() || count == 0
    }

    pub fn apply(&mut self, cameras: Cameras, applied: &ConfigurationApplied) -> bool {
        if !matches!(
            self.phase,
            Phase::Restarting(Restart::Unchanged) | Phase::Refused(Restart::Unchanged)
        ) {
            return cameras == Cameras::Running && self.legacy().is_ok();
        }
        self.phase = Phase::Applied;
        self.snapshot = Some(snapshot(
            &applied.snapshot,
            &applied.configuration_sha256,
            &applied.resolved_configuration,
            &applied.requested_configuration,
        ));
        cameras == Cameras::Unopened
    }

    pub fn start(&mut self, cameras: Cameras, startup: &Startup) -> bool {
        if self.phase == Phase::Legacy {
            return true;
        }
        let current = snapshot(
            &startup.effective_configuration_path,
            &startup.configuration_sha256,
            &startup.resolved_configuration,
            &startup.requested_configuration,
        );
        if self.phase == Phase::Initial {
            self.snapshot = Some(current);
            return true;
        }
        let restart = match self.phase {
            Phase::Restarting(restart) => Some(restart),
            Phase::Failed => return false,
            Phase::Refused(_) if cameras == Cameras::Opening => return false,
            // After a recovery marker, the new startup also needs hardware
            // and route confirmation before it can have a usable history.
            Phase::Applied | Phase::Refused(_) | Phase::Drained => Some(Restart::StayUnlocked),
            _ => None,
        };
        if let Some(restart) = restart {
            self.phase = Phase::Started(restart);
            if startup.capacity.outstanding_segments != 0 {
                return false;
            }
        }
        self.snapshot == Some(current)
    }

    pub fn next_acquisition(&mut self) {
        self.hardware_reports = 0;
    }

    pub fn hardware(&mut self) -> bool {
        self.hardware_reports = self.hardware_reports.saturating_add(1);
        if matches!(self.phase, Phase::Initial | Phase::Legacy) {
            return true;
        }
        if self.hardware_reports != 1 {
            return false;
        }
        if let Phase::Started(restart) = self.phase {
            self.phase = Phase::Hardware(restart);
        }
        !matches!(
            self.phase,
            Phase::Restarting(_) | Phase::Applied | Phase::Refused(_) | Phase::Failed
        )
    }

    pub fn acknowledgement(&mut self) -> Result<(), Conflict> {
        if let Phase::Hardware(restart) = self.phase {
            self.phase = match restart {
                Restart::Unchanged => Phase::Confirmed,
                Restart::StayUnlocked => Phase::Drained,
                Restart::RoiContext => Phase::Preview,
            };
        } else {
            fits(!matches!(
                self.phase,
                Phase::Restarting(_)
                    | Phase::Applied
                    | Phase::Started(_)
                    | Phase::Refused(_)
                    | Phase::Failed
            ))?;
        }
        Ok(())
    }

    pub fn failed_open(&mut self, cameras: Cameras, action: &str) {
        // A failed Lock invalidates its history even if startup has already
        // succeeded. Still require the remaining hardware and route evidence.
        if action == "lock" {
            match &mut self.phase {
                Phase::Started(restart) | Phase::Hardware(restart)
                    if *restart == Restart::Unchanged =>
                {
                    *restart = Restart::StayUnlocked
                }
                Phase::Confirmed => self.phase = Phase::Drained,
                _ => {}
            }
        }
        // A delayed Save or export failure says nothing about the camera attempt.
        if matches!(action, "apply" | "lock" | "restore" | "roi-context")
            && let Phase::Restarting(restart) | Phase::Refused(restart) = self.phase
        {
            self.phase = if cameras != Cameras::Unopened {
                Phase::Failed
            } else if action == "roi-context" {
                Phase::Refused(Restart::StayUnlocked)
            } else {
                Phase::Refused(restart)
            };
        }
    }

    pub fn stop(&mut self, cameras: Cameras, stopped: &AcquisitionStopped) -> Result<(), Conflict> {
        let drained = !stopped.trigger_eligible && stopped.outstanding_segments == 0;
        self.clean_stop =
            stopped.frame_triggers_stopped == Some(true) && drained && cameras != Cameras::Stopped;
        if self.unlocked() {
            fits(drained && cameras != Cameras::Stopped && self.phase != Phase::Applied)?;
        }
        Ok(())
    }

    pub fn recover(&mut self) -> Result<(), Conflict> {
        // Fresh hardware facts during recovery belong to the unchanged revision.
        // On return a Lock still needs a clean restart and fresh history.
        if self.unlocked() {
            // A second fault cannot erase missing startup evidence.
            fits(!matches!(
                self.phase,
                Phase::Applied | Phase::Started(_) | Phase::Hardware(_)
            ))?;
            self.phase = Phase::Drained;
        }
        Ok(())
    }

    pub fn recovery_ready(&self, outstanding: u64) -> bool {
        !self.unlocked() || (self.phase == Phase::Drained && outstanding == 0)
    }

    pub fn can_end(&self) -> bool {
        !matches!(
            self.phase,
            Phase::Restarting(_) | Phase::Applied | Phase::Started(_) | Phase::Hardware(_)
        )
    }
}

/// Only the sensor origin and the shape can be checked here. The camera
/// reports its maximum size to the recorder, outside this event.
fn selected_region(context: &TuningRoiContext) -> Option<ReadoutRegion> {
    let selected = CameraName::ALL
        .into_iter()
        .filter_map(|name| context.temporary_configuration.get(name.as_str()))
        .find(|camera| {
            camera.get("hardware_id").and_then(Value::as_str) == Some(context.camera_id.as_str())
        })?;
    let [x, y, width, height] = selected.get("roi")?.as_array()?.as_slice() else {
        return None;
    };
    ReadoutRegion::new(x.as_u64()?, y.as_u64()?, width.as_u64()?, height.as_u64()?).ok()
}

#[derive(PartialEq, Eq)]
struct Snapshot {
    full: [u8; 32],
    preview_base: [u8; 32],
}

/// Keep the position of every camera, including gaps, and all recording
/// settings. Temporary readout parameters and the frame rate can differ.
fn preview_base(resolved: &Map<String, Value>) -> [u8; 32] {
    let positions = CameraName::ALL.map(|name| {
        resolved
            .get(name.as_str())
            .map(|camera| (name.as_str(), camera.get("hardware_id")))
    });
    let facts = (positions, resolved.get("recording"));
    let bytes = serde_json::to_vec(&facts).expect("JSON values serialize");
    Sha256::digest(bytes).into()
}

/// A stable representation of just the values common to both event types.
fn snapshot(
    path: &str,
    digest: &str,
    resolved: &Map<String, Value>,
    requested: &Map<String, Value>,
) -> Snapshot {
    let facts = (path, digest, resolved, requested);
    let bytes = serde_json::to_vec(&facts).expect("strings and JSON values serialize");
    Snapshot {
        full: Sha256::digest(bytes).into(),
        preview_base: preview_base(resolved),
    }
}
