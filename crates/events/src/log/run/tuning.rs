//! A planned restart drains every recording. A fault still has to go through
//! recovery, even when it happens during the final checks for Apply.

use super::{Cameras, Conflict, Recording, Recovery, Run, fits, has_stopped};
use crate::{AcquisitionStopped, ConfigurationApplied, Startup, TuningLocked, TuningRestarting};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

#[derive(Default)]
pub(super) struct Tuning {
    phase: Phase,
    /// Compare the next startup with the last announced settings, including
    /// on Lock when the revision does not change. Retain no settings trees.
    snapshot: Option<[u8; 32]>,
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
    /// A refusal before camera use permits another attempt under the same marker.
    Refused,
    /// Camera use during a failed attempt requires a stop and a new marker.
    Failed,
}

/// Only an unchanged restart can discard the history accumulated while
/// editing. Apply, restoration and a failed Lock all leave editing unlocked.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Restart {
    Unchanged,
    StayUnlocked,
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
            Phase::Drained | Phase::Confirmed | Phase::Failed
        ) && self.cameras == Cameras::Stopped
            && self.tuning.clean_stop
            && self.tuning.drained(self.accepted.len())
            && self.recovery == Recovery::None
            && !self.is_recovering
            && self.troubles.first().is_none();
        let index = self.advance_acquisition(event.next_acquisition_index);
        // A failed candidate needs a new acquisition for restoration. Its
        // settings are unchanged, but these images still belong to tuning.
        let purpose = if self.tuning.phase == Phase::Failed {
            Restart::StayUnlocked
        } else {
            Restart::Unchanged
        };
        self.tuning.phase = Phase::Restarting(purpose);
        self.tuning.clean_stop = false;
        index.and(fits(safe && due))
    }

    pub(super) fn lock(&mut self, locked: &TuningLocked) -> Result<(), Conflict> {
        if matches!(self.tuning.phase, Phase::Initial | Phase::Legacy) {
            return self.tuning.legacy();
        }
        fits(
            self.tuning.phase == Phase::Confirmed
                && locked
                    .pre_trigger_frames
                    .is_some_and(|frames| self.has_history(frames))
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
            Phase::Restarting(Restart::Unchanged) | Phase::Refused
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
            Phase::Refused if cameras == Cameras::Opening => return false,
            // After a recovery marker, the new startup also needs hardware
            // and route confirmation before it can have a usable history.
            Phase::Applied | Phase::Refused | Phase::Drained => Some(Restart::StayUnlocked),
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
            Phase::Restarting(_) | Phase::Applied | Phase::Refused | Phase::Failed
        )
    }

    pub fn acknowledgement(&mut self) -> Result<(), Conflict> {
        if let Phase::Hardware(restart) = self.phase {
            self.phase = match restart {
                Restart::Unchanged => Phase::Confirmed,
                Restart::StayUnlocked => Phase::Drained,
            };
        } else {
            fits(!matches!(
                self.phase,
                Phase::Restarting(_)
                    | Phase::Applied
                    | Phase::Started(_)
                    | Phase::Refused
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
                Phase::Started(restart) | Phase::Hardware(restart) => {
                    *restart = Restart::StayUnlocked
                }
                Phase::Confirmed => self.phase = Phase::Drained,
                _ => {}
            }
        }
        // A delayed Save or export failure says nothing about the camera attempt.
        if matches!(action, "apply" | "lock" | "restore")
            && matches!(self.phase, Phase::Restarting(_) | Phase::Refused)
        {
            self.phase = if cameras == Cameras::Unopened {
                Phase::Refused
            } else {
                Phase::Failed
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

/// A stable representation of just the values common to both event types.
fn snapshot(
    path: &str,
    digest: &str,
    resolved: &Map<String, Value>,
    requested: &Map<String, Value>,
) -> [u8; 32] {
    let facts = (path, digest, resolved, requested);
    let bytes = serde_json::to_vec(&facts).expect("strings and JSON values serialize");
    Sha256::digest(bytes).into()
}
