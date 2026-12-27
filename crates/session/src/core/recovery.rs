//! An episode lasts from the first fault until capture is ready again. The caller
//! decides when to open cameras and tells us about each actual attempt.

use cam_recorder_events::{
    EventBody, Fault, HostNanos, RecoveryCancelled, RecoveryComplete, RecoveryEpisode,
    RecoveryFailed, RecoveryHistoryReady, RecoveryRestarting, RecoveryRetry, RecoveryStarted,
    StopReason,
};

use super::{Core, Disposition, Gate, PlanError};

pub(super) struct Recovery {
    pub since: HostNanos,
    fault: Fault,
    attempts: u64,
}

impl Recovery {
    fn episode(&self, now: HostNanos) -> RecoveryEpisode {
        RecoveryEpisode {
            fault: self.fault.clone(),
            episode_attempts: self.attempts,
            elapsed_ns: now.0.saturating_sub(self.since.0),
        }
    }
}

impl Core {
    pub(super) fn start_recovery(&mut self, fault: Fault) {
        self.cancel_restart();
        // A fault during an operator Lock requires a new Lock after recovery.
        if self.gate == Gate::Locking {
            self.gate = Gate::Unlocked;
        }
        self.recovery.get_or_insert_with(|| Recovery {
            since: self.capture.lost_at().unwrap_or(self.now),
            fault: fault.clone(),
            attempts: 0,
        });
        self.log(EventBody::RecoveryStarted(Box::new(RecoveryStarted {
            fault,
        })));
    }

    pub(super) fn replacing(&mut self) {
        self.log(EventBody::RecoveryAcquisitionStopped(
            self.stopped_outputs(self.recordings.len()),
        ));
        let next_acquisition_index = self
            .acquisition
            .checked_add(1)
            .expect("acquisition number overflow");
        self.log(EventBody::RecoveryRestarting(RecoveryRestarting {
            next_acquisition_index,
        }));
        self.acquisition = next_acquisition_index;
    }

    pub fn recovery_since(&self) -> Option<HostNanos> {
        self.recovery.as_ref().map(|one| one.since)
    }

    pub fn opening(&mut self) -> Result<(), PlanError> {
        if self.can_open_for_change() {
            self.opening = true;
            return Ok(());
        }
        if self.disposition != Disposition::Recovering || self.closed.is_none() || self.opening {
            return Err(PlanError::NotRecovering);
        }
        let recovery = self.recovery.as_mut().ok_or(PlanError::NotRecovering)?;
        self.opening = true;
        recovery.attempts += 1;
        Ok(())
    }

    pub fn retry(&mut self, reason: String, now: HostNanos) {
        self.advance(now);
        if let Some(recovery) = &self.recovery {
            self.log(EventBody::RecoveryRetry(Box::new(RecoveryRetry {
                reason,
                episode: recovery.episode(self.now),
            })));
        }
    }

    pub(super) fn history_ready(&mut self) {
        let window = self.plan.revision.settings().recording.window;
        self.log(EventBody::RecoveryHistoryReady(RecoveryHistoryReady {
            pre_trigger_frames: u64::from(window.pre_trigger_frames()),
            outstanding_segments: self.capacity().outstanding_segments,
        }));
    }

    pub(super) fn recovered(&mut self) {
        self.disposition = Disposition::Recording;
        let open = !self.gate_closed();
        self.ready_since = open.then_some(self.now);
        if let Some(recovery) = self.recovery.take() {
            let recording = &self.plan.revision.settings().recording;
            self.log(EventBody::RecoveryComplete(Box::new(RecoveryComplete {
                pre_trigger_frames: u64::from(recording.window.pre_trigger_frames()),
                outstanding_segments: self.capacity().outstanding_segments,
                trigger_gate_open: open,
                trigger_eligible: open
                    && (recording.keyboard_enabled || recording.front_gpio_enabled),
                episode: recovery.episode(self.now),
            })));
        }
    }

    pub(super) fn cancel_recovery(&mut self, reason: &StopReason) {
        if matches!(
            reason,
            StopReason::CtrlC
                | StopReason::Sigterm
                | StopReason::Sighup
                | StopReason::TerminalClosed
        ) && let Some(recovery) = self.recovery.take()
        {
            self.recovery_cancelled = true;
            self.log(EventBody::RecoveryCancelled(Box::new(RecoveryCancelled {
                reason: reason.clone(),
                episode: recovery.episode(self.now),
            })));
        }
    }

    pub(super) fn check_recovery(&mut self) {
        if self.is_stopping()
            && let Some(recovery) = self.recovery.take()
        {
            let message = self
                .problem
                .as_ref()
                .map(|one| &one.message)
                .unwrap_or(&recovery.fault.reason);
            self.log(EventBody::RecoveryFailed(Box::new(RecoveryFailed {
                message: message.clone(),
                diagnostic: None,
                episode: recovery.episode(self.now),
            })));
        }
    }
}
