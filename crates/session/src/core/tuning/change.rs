//! Prepare an opening while the committed recording revision is still current.
//! Only a successful selector restart may move both owners to the next revision.

use cam_recorder_camera_protocol::{OpenRequest, Opened};
use cam_recorder_events::{
    AcknowledgementRoute, ErrorType, EventBody, HostNanos, Startup, TuningOperationFailed,
};
use cam_recorder_images::ImagePool;
use cam_recorder_segments::State;

use super::{Core, Disposition, Gate, PlanError, RestartPurpose};
use crate::plan::{Cameras, Revision};

pub(crate) struct TuningStart<'a> {
    pub process: u32,
    pub opened: &'a Opened,
    pub request: &'a OpenRequest,
    pub pool: &'a ImagePool,
    pub route: &'a AcknowledgementRoute,
    pub revision: Option<Revision>,
    pub events: Vec<EventBody>,
}

pub(super) struct Change {
    operation: String,
    phase: Phase,
}

enum Phase {
    Retiring,
    Ready,
    Starting(Box<Installation>),
    /// A rejected Start still needs a safe retirement before Restore.
    Refused(String),
}

struct Installation {
    revision: Revision,
    number: u32,
    previous_pool_bytes: u64,
    opened: Opened,
    events: Vec<EventBody>,
}

impl Change {
    pub(super) fn new(operation: String) -> Self {
        Self {
            operation,
            phase: Phase::Retiring,
        }
    }

    fn failure(&self, purpose: RestartPurpose, message: String) -> EventBody {
        EventBody::TuningOperationFailed(TuningOperationFailed {
            operation: self.operation.clone(),
            action: match purpose {
                RestartPurpose::Apply => "apply",
                RestartPurpose::Preview(_) => "roi-context",
                RestartPurpose::Restore => "restore",
                RestartPurpose::Lock => unreachable!("Lock does not replace the camera process"),
            }
            .into(),
            message,
            diagnostic: None,
        })
    }
}

impl Core {
    pub(crate) fn images_started(&self) -> bool {
        self.capture.running() && !self.capture.is_lost()
    }

    /// The stop flag may precede the stop message in the queue.
    pub(crate) fn cancel_pending_start(&mut self) {
        if self.awaiting_lock_start() || self.awaiting_change_start() {
            self.stop_pulses();
        }
    }

    fn change(&self) -> Option<&Change> {
        self.tuning.as_ref()?.change.as_ref()
    }

    pub(in crate::core) fn awaiting_change_start(&self) -> bool {
        self.change()
            .is_some_and(|change| matches!(change.phase, Phase::Starting(_)))
    }

    /// Only capture timing and selection may use proposed settings. Requests,
    /// logs and recordings continue to see the last committed revision.
    pub(in crate::core) fn capture_revision(&self) -> &Revision {
        match self.change().map(|change| &change.phase) {
            Some(Phase::Starting(proposal)) => &proposal.revision,
            _ => &self.plan.revision,
        }
    }

    pub(crate) fn previewing(&self) -> bool {
        self.tuning
            .as_ref()
            .is_some_and(|controller| controller.recording_pool_bytes.is_some())
    }

    /// Only loss of a confirmed preview permits recovery with another
    /// mapping. The old layout may represent a much larger sensor area.
    pub(in crate::core) fn recover_pool(
        &mut self,
        pool: Option<&ImagePool>,
        request: &OpenRequest,
        opened: &Opened,
    ) -> Result<(), PlanError> {
        let Some(pool) = pool else {
            return if self.previewing() {
                Err(PlanError::OtherSettings)
            } else {
                Ok(())
            };
        };
        let controller = self.tuning.as_mut().ok_or(PlanError::NotRecovering)?;
        if controller.recording_pool_bytes != Some(pool.bytes())
            || self.gate != Gate::Unlocked
            || request.slot_layout(&opened.applied).as_ref() != Some(pool.layout())
            || pool.usage().free != pool.slots()
        {
            return Err(PlanError::OtherSettings);
        }
        self.pool_bytes = pool.bytes();
        controller.recording_pool_bytes = None;
        Ok(())
    }

    fn ready_for_change(&self) -> bool {
        matches!(
            self.disposition,
            Disposition::Replacing(
                RestartPurpose::Apply | RestartPurpose::Preview(_) | RestartPurpose::Restore
            )
        ) && self.gate == Gate::Unlocked
            && self.recovery.is_none()
            && self.closed.as_ref().is_some_and(|closed| closed.is_safe())
            && self
                .change()
                .is_some_and(|change| matches!(change.phase, Phase::Ready))
            && self.is_drained()
            && self.pulse.is_idle()
            && self.selector.as_ref().is_some_and(|selector| {
                selector.state() == State::Tuning && selector.acknowledgement_low()
            })
    }

    pub(in crate::core) fn can_open_for_change(&self) -> bool {
        !self.opening && self.ready_for_change()
    }

    /// The candidate opening was refused or abandoned before starting.
    pub(crate) fn restore_after_refusal(
        &mut self,
        message: String,
        now: HostNanos,
    ) -> Result<(), PlanError> {
        self.advance(now);
        let Disposition::Replacing(purpose @ (RestartPurpose::Apply | RestartPurpose::Preview(_))) =
            self.disposition
        else {
            return Err(PlanError::NotRecovering);
        };
        if !self.can_open_for_change() {
            return Err(PlanError::NotRecovering);
        }
        let failure = self.change().unwrap().failure(purpose, message);
        self.log(failure);
        self.disposition = Disposition::Replacing(RestartPurpose::Restore);
        Ok(())
    }

    pub(crate) fn stage_for_tuning(
        &mut self,
        next: TuningStart<'_>,
        now: HostNanos,
    ) -> Result<(), PlanError> {
        self.advance(now);
        if !self.opening || !self.ready_for_change() {
            return Err(PlanError::NotRecovering);
        }
        if !next.route.validated || next.route != &self.plan.route {
            return Err(PlanError::ChangedHardware);
        }
        let Disposition::Replacing(purpose) = self.disposition else {
            return Err(PlanError::NotRecovering);
        };
        let revision = match (purpose, next.revision) {
            (RestartPurpose::Apply, Some(revision)) => {
                revision.check_tuning(&self.plan.revision)?;
                revision
            }
            (RestartPurpose::Preview(camera), Some(revision)) => {
                revision.check_preview(&self.plan.revision, camera)?;
                revision
            }
            (RestartPurpose::Restore, None) => self.plan.revision.clone(),
            _ => return Err(PlanError::OtherSettings),
        };
        let number = u32::try_from(revision.number).map_err(|_| PlanError::OtherSettings)?;
        revision.check_request(Some(next.request))?;
        if next.request.slot_layout(&next.opened.applied).as_ref() != Some(next.pool.layout()) {
            return Err(PlanError::OtherSettings);
        }
        let cameras = Cameras::replacement(
            &revision,
            &self.plan.opened,
            next.opened,
            purpose != RestartPurpose::Restore,
        )?;
        let controller = self.tuning.as_mut().unwrap();
        let previous = controller
            .startup
            .as_deref()
            .ok_or(PlanError::NotRecovering)?;
        check_events(
            &next.events,
            purpose,
            previous,
            next.route,
            &revision,
            &cameras,
        )?;
        controller.change.as_mut().unwrap().phase = Phase::Starting(Box::new(Installation {
            revision,
            number,
            previous_pool_bytes: self.pool_bytes,
            opened: next.opened.clone(),
            events: next.events,
        }));
        self.processes[1] = next.process;
        self.pool_bytes = next.pool.bytes();
        self.cameras = cameras;
        self.reset_capture();
        Ok(())
    }

    /// Called only after the new baseline and selector restart succeeded.
    pub(in crate::core) fn confirm_change_start(&mut self) -> bool {
        let Some(controller) = &mut self.tuning else {
            return true;
        };
        let Some(Change {
            phase: Phase::Starting(proposal),
            ..
        }) = &controller.change
        else {
            return true;
        };
        let Disposition::Replacing(purpose) = self.disposition else {
            self.fail(ErrorType::Hardware, "Unexpected camera restart".into());
            return false;
        };
        if !controller.admission.started(purpose, proposal.number) {
            self.fail(
                ErrorType::Acquisition,
                "The controller did not confirm the new acquisition.".into(),
            );
            return false;
        }
        let Phase::Starting(proposal) = controller.change.take().unwrap().phase else {
            unreachable!()
        };
        self.disposition = Disposition::Recording;
        if matches!(purpose, RestartPurpose::Preview(_)) {
            controller.recording_pool_bytes = Some(proposal.previous_pool_bytes);
            // Keep the committed revision, hardware identity and Lock evidence.
            for body in proposal.events {
                self.log(body);
            }
        } else {
            controller.recording_pool_bytes = None;
            self.plan.revision = proposal.revision;
            self.plan.opened = proposal.opened;
            for body in proposal.events {
                self.announce(body, self.now);
            }
        }
        true
    }

    pub(in crate::core) fn refused_change_start(&mut self, message: String) -> bool {
        if !matches!(
            self.disposition,
            Disposition::Replacing(RestartPurpose::Apply | RestartPurpose::Preview(_))
        ) || !self.awaiting_change_start()
        {
            return false;
        }
        self.tuning.as_mut().unwrap().change.as_mut().unwrap().phase = Phase::Refused(message);
        true
    }

    pub(super) fn retired_for_change(&mut self) {
        let Some(change) = self.tuning.as_mut().and_then(|one| one.change.as_mut()) else {
            return;
        };
        // A failed Start has its own acquisition and shutdown evidence. Log
        // the failure after that evidence, before opening a fresh acquisition.
        if let Phase::Refused(message) = std::mem::replace(&mut change.phase, Phase::Ready) {
            let Disposition::Replacing(purpose) = self.disposition else {
                unreachable!("only a planned replacement retires a refused start");
            };
            let failure = change.failure(purpose, message);
            self.log(failure);
            self.disposition = Disposition::Replacing(RestartPurpose::Restore);
        }
    }

    pub(super) fn cancel_change(&mut self) {
        let Some(change) = self.tuning.as_mut().and_then(|one| one.change.take()) else {
            return;
        };
        if let Disposition::Replacing(purpose) = self.disposition
            && !matches!(change.phase, Phase::Retiring)
        {
            let message = match &change.phase {
                Phase::Refused(message) => message.clone(),
                _ => "The replacement ended before the new acquisition was confirmed.".into(),
            };
            self.log(change.failure(purpose, message));
        }
    }
}

fn check_events(
    events: &[EventBody],
    purpose: RestartPurpose,
    previous: &Startup,
    route: &AcknowledgementRoute,
    revision: &Revision,
    cameras: &Cameras,
) -> Result<(), PlanError> {
    let [
        prefix @ ..,
        EventBody::FrontGpioStartup(gpio),
        description,
        EventBody::HardwareConfiguration(hardware),
        EventBody::AcknowledgementStartup(ack),
    ] = events
    else {
        return Err(PlanError::OtherSettings);
    };
    if gpio != &route.details.gpio || ack != route || hardware.camera_ids != cameras.ids {
        return Err(PlanError::ChangedHardware);
    }
    if let RestartPurpose::Preview(camera) = purpose {
        let EventBody::TuningRoiContext(context) = description else {
            return Err(PlanError::OtherSettings);
        };
        if !prefix.is_empty()
            || context.camera_id != revision.settings().cameras[&camera].hardware_id
            || serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(
                revision.applied.canonical_json(),
            )
            .as_ref()
            .ok()
                != Some(&context.temporary_configuration)
        {
            return Err(PlanError::OtherSettings);
        }
        return Ok(());
    }
    let EventBody::Startup(startup) = description else {
        return Err(PlanError::OtherSettings);
    };
    let snapshot_matches = match (purpose, prefix) {
        (RestartPurpose::Apply, [EventBody::ConfigurationApplied(change)]) => {
            change.snapshot == startup.effective_configuration_path
                && change.configuration_sha256 == startup.configuration_sha256
                && change.resolved_configuration == startup.resolved_configuration
                && change.requested_configuration == startup.requested_configuration
                && change.snapshot
                    == format!(
                        "{}/effective-session-{:04}.toml",
                        previous.run_directory, revision.number
                    )
        }
        (RestartPurpose::Restore, []) => {
            previous.effective_configuration_path == startup.effective_configuration_path
        }
        _ => false,
    };
    if !snapshot_matches
        || !revision.matches_startup(startup)
        || startup.configuration_path != previous.configuration_path
        || startup.run_directory != previous.run_directory
        || startup.run_id != previous.run_id
        || startup.machine != previous.machine
        || startup.filename_template != previous.filename_template
        || startup.keyboard_binding != previous.keyboard_binding
        || startup.front_gpio_enabled != previous.front_gpio_enabled
    {
        return Err(PlanError::OtherSettings);
    }
    Ok(())
}
