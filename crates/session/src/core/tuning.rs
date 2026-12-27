//! Unlock closes admission without ending capture. Recovery can interrupt any
//! of these phases, but never changes an Unlock into permission to record.

use cam_recorder_camera_protocol::LINK_ERRORS_LIMIT;
use cam_recorder_events::{
    AcknowledgementOutput, ErrorType, EventBody, HardwareConfiguration, HostNanos, RejectionReason,
    Startup, TuningLocked, TuningRestarting, TuningUnlocked,
};
use cam_recorder_segments::State;

use super::{Closed, Core, Disposition, PlanError, since};

/// The optional tuning controller. Both calls run on the session owner and
/// must not block. No controller is consulted on the per-image path.
pub trait Admission: Send {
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
        matches!(self, Self::Draining | Self::Unlocked | Self::Locking)
    }
}

pub(super) struct Controller {
    admission: Box<dyn Admission>,
    /// A Lock uses the very same open cameras. Repeat the facts of this open
    /// with the new acquisition number, even after several Locks.
    startup: Option<Box<Startup>>,
    hardware: Option<HardwareConfiguration>,
    waiting_for_links: Option<HostNanos>,
}

impl Controller {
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
            waiting_for_links: None,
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

    /// The selector and counters have proved readiness. No other owner turn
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

    pub fn retire_for_tuning(&mut self, purpose: RestartPurpose, now: HostNanos) -> bool {
        self.advance(now);
        let Some(tuning) = &self.tuning else {
            return false;
        };
        if !self.tuning_drained() || tuning.startup.is_none() || tuning.hardware.is_none() {
            return false;
        }
        if purpose == RestartPurpose::Lock {
            self.gate = Gate::Locking;
        }
        self.disposition = Disposition::Replacing(purpose);
        self.stop_pulses();
        self.settle();
        true
    }

    /// Stopped precedes the final camera-side counters. Keep those counters
    /// with their acquisition, even if the next one uses the same process.
    pub(super) fn wait_for_links(&mut self) {
        if self.disposition == Disposition::Replacing(RestartPurpose::Lock)
            && let Some(tuning) = &mut self.tuning
        {
            tuning.waiting_for_links = Some(self.now);
        }
    }

    pub(super) fn check_links(&mut self) {
        if self.disposition == Disposition::Replacing(RestartPurpose::Lock)
            && let Some(start) = self.tuning.as_ref().and_then(|one| one.waiting_for_links)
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
        let Some(tuning) = &mut self.tuning else {
            return;
        };
        if tuning.waiting_for_links.take().is_none() {
            return;
        }
        let mut startup = tuning.startup.clone().expect("Lock requires startup");
        let hardware = tuning.hardware.clone().expect("Lock requires hardware");
        startup.capacity = self.capacity();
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
        self.log(EventBody::Startup(startup));
        self.log(EventBody::HardwareConfiguration(hardware));
        self.log(EventBody::AcknowledgementStartup(self.plan.route.clone()));
        // Start waits for the next caught-up turn and its stop check.
    }

    pub(super) fn tuning_replacing(&mut self) {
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
