//! Unlock closes admission without ending capture. Recovery can interrupt any
//! of these phases, but never changes an Unlock into permission to record.

mod change;

use cam_recorder_camera_protocol::LINK_ERRORS_LIMIT;
use cam_recorder_events::{
    AcknowledgementOutput, ErrorType, EventBody, HardwareConfiguration, HostNanos, RejectionReason,
    Startup, TuningLocked, TuningOperationFailed, TuningRestarting, TuningUnlocked,
};
use cam_recorder_model::CameraName;
use cam_recorder_segments::State;
use change::Change;
pub(crate) use change::TuningStart;

use super::{Closed, Core, Disposition, PlanError, since};

/// The optional tuning controller. Calls run on the session owner and
/// must not block. No controller is consulted on the per-image path.
pub trait Admission: Send {
    /// Confirm Apply, Preview or Restore once the new start has a usable baseline.
    /// A refusal stops capture without installing or announcing the revision.
    fn started(&mut self, _purpose: RestartPurpose, _number: u32) -> bool {
        false
    }

    /// Only the first sample of Front GPI0 is still missing for this restart.
    fn waiting_for_input(&mut self) {}

    /// Complete the current Restart action with this instant as the lower
    /// bound for new requests. A refusal keeps the gate closed.
    fn ready(&mut self, now: HostNanos) -> bool;

    /// Which revision may record a request detected at this instant?
    fn may_record(&self, detected: HostNanos) -> Result<u32, RejectionReason>;
}

/// Only Lock keeps the current camera process and can reopen admission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestartPurpose {
    Lock,
    Apply,
    /// Temporary full-sensor acquisition. Only Restore may follow it.
    Preview(CameraName),
    Restore,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Gate {
    Open,
    /// Waiting for the first history with a tuning controller.
    Arming,
    /// The first Unlock has not been announced yet.
    Draining,
    Unlocked,
    /// A separate restart with unchanged settings, requested by the operator.
    Locking,
}

impl Gate {
    pub(super) fn tuning(self) -> bool {
        self.stays_unlocked() || self == Self::Locking
    }

    pub(super) fn stays_unlocked(self) -> bool {
        matches!(self, Self::Draining | Self::Unlocked)
    }
}

pub(super) struct Controller {
    admission: Box<dyn Admission>,
    /// A Lock uses the very same open cameras. Repeat the facts of this open
    /// with the new acquisition number, even after several Locks.
    startup: Option<Box<Startup>>,
    hardware: Option<HardwareConfiguration>,
    /// During preview keep the committed pool size for a possible recovery.
    recording_pool_bytes: Option<u64>,
    lock: Option<Lock>,
    change: Option<Change>,
}

struct Lock {
    operation: String,
    phase: LockPhase,
}

enum LockPhase {
    Stopping,
    WaitingForLinks(HostNanos),
    ReadyToStart,
    Starting,
}

impl Controller {
    pub(super) fn waiting_for_input(&mut self) {
        self.admission.waiting_for_input();
    }

    pub(super) fn remember(&mut self, body: &EventBody) {
        match body {
            EventBody::Startup(startup) => {
                self.startup = Some(startup.clone());
                self.hardware = None;
            }
            EventBody::HardwareConfiguration(hardware) => self.hardware = Some(hardware.clone()),
            _ => {}
        }
    }
}

impl Core {
    pub fn set_admission(&mut self, admission: impl Admission + 'static) -> Result<(), PlanError> {
        if self.tuning.is_some()
            || !self.capture.waiting()
            || self.selector.is_some()
            || self.is_stopping()
        {
            return Err(PlanError::NotRecovering);
        }
        self.managed = true;
        self.gate = Gate::Arming;
        self.tuning = Some(Box::new(Controller {
            admission: Box::new(admission),
            startup: None,
            hardware: None,
            recording_pool_bytes: None,
            lock: None,
            change: None,
        }));
        Ok(())
    }

    pub(super) fn may_record(&self, detected: HostNanos) -> Result<(), RejectionReason> {
        if self.is_stopping() {
            return Err(RejectionReason::ShuttingDown);
        }
        if self.gate.tuning() {
            return Err(RejectionReason::Tuning);
        }
        if self.waiting_for_slot() {
            return Err(RejectionReason::WriterBusy);
        }
        if self.gate_closed() || !self.capture.watches_input() || self.selector.is_none() {
            return Err(RejectionReason::NotArmed);
        }
        if let Some(tuning) = &self.tuning
            && u64::from(tuning.admission.may_record(detected)?) != self.plan.revision.number
        {
            return Err(RejectionReason::Tuning);
        }
        Ok(())
    }

    /// Apply an accepted Unlock before the next request or commitment.
    pub fn begin_tuning(&mut self, now: HostNanos) {
        self.advance(now);
        if self.is_stopping() {
            return;
        }
        self.ready_since = None;
        match self.gate {
            Gate::Arming | Gate::Open => {
                self.gate = Gate::Draining;
                // During recovery, reopen must finish the old recovery first.
                if self.disposition == Disposition::Recording {
                    self.drain_selector();
                }
            }
            // The previous Unlock is still in effect until TuningLocked.
            Gate::Locking => self.gate = Gate::Unlocked,
            Gate::Draining | Gate::Unlocked => {}
        }
        self.settle();
    }

    pub(super) fn drain_selector(&mut self) {
        if let Some(selector) = &mut self.selector
            && matches!(
                selector.state(),
                State::Filling | State::Armed | State::Capturing
            )
            && let Err(error) = selector.begin_tuning()
        {
            self.fail(ErrorType::Acquisition, error.to_string());
        }
    }

    fn drained_for_tuning(&self) -> bool {
        self.disposition == Disposition::Recording
            && self.capture.running()
            && self.pulse.is_idle()
            && self.is_drained()
            && self
                .selector
                .as_ref()
                .is_some_and(|one| one.state() == State::Tuning && one.acknowledgement_low())
    }

    pub(super) fn finish_tuning_drain(&mut self) {
        if self.gate == Gate::Draining && self.drained_for_tuning() {
            self.gate = Gate::Unlocked;
            self.log(EventBody::TuningUnlocked(TuningUnlocked {
                explicit_restarts: true,
            }));
        }
    }

    /// The owner may acknowledge a Drain only after all writer releases.
    pub fn tuning_drained(&self) -> bool {
        self.gate == Gate::Unlocked && self.drained_for_tuning()
    }

    /// The selector is ready, with fresh counters after any restart. No other owner turn
    /// (and in particular no request) runs between this check and admission.
    pub(super) fn locked(&mut self) {
        if let Some(tuning) = &mut self.tuning
            && !tuning.admission.ready(self.now)
        {
            self.fail(
                ErrorType::Acquisition,
                "The controller did not confirm the recording revision.".into(),
            );
            return;
        }
        if self.gate == Gate::Locking {
            let window = self.plan.revision.settings().recording.window;
            self.log(EventBody::TuningLocked(TuningLocked {
                capacity: self.capacity(),
                pre_trigger_frames: Some(u64::from(window.pre_trigger_frames())),
            }));
        }
        self.gate = Gate::Open;
    }

    pub fn retire_for_tuning(
        &mut self,
        purpose: RestartPurpose,
        operation: String,
        now: HostNanos,
    ) -> bool {
        self.advance(now);
        let Some(tuning) = &self.tuning else {
            return false;
        };
        if !self.tuning_drained()
            || tuning.startup.is_none()
            || tuning.hardware.is_none()
            || self.previewing() != (purpose == RestartPurpose::Restore)
        {
            return false;
        }
        if purpose == RestartPurpose::Lock {
            self.gate = Gate::Locking;
            self.tuning.as_mut().unwrap().lock = Some(Lock {
                operation,
                phase: LockPhase::Stopping,
            });
        } else {
            self.tuning.as_mut().unwrap().change = Some(Change::new(operation));
        }
        self.disposition = Disposition::Replacing(purpose);
        self.stop_pulses();
        self.settle();
        true
    }

    /// Stopped precedes the final camera-side counters. Keep those counters
    /// with their acquisition, even if the next one uses the same process.
    pub(super) fn wait_for_links(&mut self) {
        if let Some(lock) = self.tuning.as_mut().and_then(|one| one.lock.as_mut())
            && matches!(lock.phase, LockPhase::Stopping)
        {
            lock.phase = LockPhase::WaitingForLinks(self.now);
        }
    }

    pub(super) fn links_received(&mut self) {
        if let Some(lock) = self.tuning.as_mut().and_then(|one| one.lock.as_mut())
            && matches!(lock.phase, LockPhase::WaitingForLinks(_))
        {
            lock.phase = LockPhase::ReadyToStart;
        }
    }

    pub(super) fn check_links(&mut self) {
        if self.disposition == Disposition::Replacing(RestartPurpose::Lock)
            && let Some(lock) = self.tuning.as_ref().and_then(|one| one.lock.as_ref())
            && let LockPhase::WaitingForLinks(start) = lock.phase
            && since(start, self.now) > LINK_ERRORS_LIMIT + self.plan.limits.final_counts
        {
            self.fail(
                ErrorType::Timeout,
                "The cameras did not finish their link reports after stopping.".into(),
            );
        }
    }

    pub(super) fn restart_lock(&mut self) {
        if self.disposition != Disposition::Replacing(RestartPurpose::Lock) {
            return;
        }
        let Some(lock) = self.tuning.as_mut().and_then(|one| one.lock.as_mut()) else {
            return;
        };
        if !matches!(lock.phase, LockPhase::ReadyToStart) {
            return;
        }
        lock.phase = LockPhase::Starting;
        // The successful Stop read back the generator. ACK was proved low
        // before Stop and no trigger has been possible in between.
        let closed = Closed {
            frame_triggers_stopped: Some(true),
            acknowledgement: AcknowledgementOutput::Low,
        };
        self.log_acquisition_stopped(&closed);
        self.closed = Some(closed);
        self.tuning_replacing();
        self.reset_capture();
        self.disposition = Disposition::Recording;
    }

    pub(super) fn awaiting_lock_start(&self) -> bool {
        self.tuning
            .as_ref()
            .and_then(|one| one.lock.as_ref())
            .is_some_and(|lock| matches!(lock.phase, LockPhase::Starting))
    }

    /// The new baseline is usable. Replay the facts of this open before
    /// logging readings that the helper sent ahead of the start reply.
    pub(super) fn confirm_lock_start(&mut self) {
        if !self.awaiting_lock_start() {
            return;
        }
        let tuning = self.tuning.as_mut().unwrap();
        tuning.lock = None;
        let mut startup = tuning.startup.clone().expect("Lock requires startup");
        let hardware = tuning.hardware.clone().expect("Lock requires hardware");
        startup.capacity = self.capacity();
        self.log(EventBody::FrontGpioStartup(
            self.plan.route.details.gpio.clone(),
        ));
        self.log(EventBody::Startup(startup));
        self.log(EventBody::HardwareConfiguration(hardware));
        self.log(EventBody::AcknowledgementStartup(self.plan.route.clone()));
    }

    pub(super) fn cancel_restart(&mut self) {
        self.cancel_change();
        if let Some(lock) = self.tuning.as_mut().and_then(|one| one.lock.take())
            && matches!(lock.phase, LockPhase::Starting)
        {
            self.log(EventBody::TuningOperationFailed(TuningOperationFailed {
                operation: lock.operation,
                action: "lock".into(),
                message: "Lock ended before the new acquisition was confirmed.".into(),
                diagnostic: None,
            }));
        }
    }

    pub(super) fn tuning_replacing(&mut self) {
        self.retired_for_change();
        let next_acquisition_index = self
            .acquisition
            .checked_add(1)
            .expect("acquisition number overflow");
        self.log(EventBody::TuningRestarting(TuningRestarting {
            next_acquisition_index,
            stopped: self.stopped_outputs(self.recordings.len()),
        }));
        self.acquisition = next_acquisition_index;
    }
}
