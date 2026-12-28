//! Who is in control, what state the cameras are in, and when recording is allowed.

use std::sync::{Arc, Weak};

use cam_recorder_config::{AppliedSession, RequestedSession, Session, TunedValues};
use cam_recorder_events::{HostNanos, RejectionReason};
use cam_recorder_model::CameraName;

use crate::{
    action::{
        Action, CameraAction, CameraActionId, CameraTask, Committed, FileContent, FileProblem,
        LastingAction, LastingActionId, LastingTask, RecoveryId, Revision, RunId,
    },
    apply::{ApplyReport, ApplyResult, NotStarted, Rejected, Trial, judge, rounded},
    command::{Accepted, Command, Handled, Lease, Refusal, RefusalReason, Request, Version},
    field::{self, Field, changes},
    limits::{FieldError, Limits, check_draft, check_edit},
    rate::{Conflict, Suggestion, SuggestionKind, check_exposure},
    receipts::{Known, Receipts},
    status::{CameraState, FileState, Operation, OperationState, Phase, Status},
};

const STOPPING: &str = "the recorder is stopping";
const NOT_CONFIRMED: &str =
    "it is not certain that the disk keeps the session file after a power failure";

#[derive(Clone, Debug)]
enum State {
    /// Only [`Tuning::ready`] leads here.
    Locked {
        since: HostNanos,
    },
    Draining(LastingActionId),
    Unlocked,
    Changing(Change, Step),
    Locking {
        /// Whether an operator locked the settings, or the recorder does this on its own.
        after_tuning: bool,
        waiting_for_input: bool,
    },
}

#[derive(Clone, Copy, Debug)]
enum Change {
    Apply,
    Preview(CameraName),
}

/// Each step ends with the result of its camera action.
#[derive(Clone, Debug)]
enum Step {
    Trying {
        action: CameraActionId,
        candidate: Box<RequestedSession>,
        /// What the cameras go back to if nothing was changed.
        before: CameraState,
    },
    StartingPreview(CameraActionId),
    Committing {
        action: CameraActionId,
        revision: Box<Revision>,
    },
    Restoring {
        action: CameraActionId,
        /// Only EndRegionEdit starts from a running, verified preview.
        active_preview: Option<CameraName>,
    },
    Resuming(CameraActionId),
}

/// An open action that starts images outside of an Apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Images {
    Restart(CameraActionId),
    Resume(CameraActionId),
}

/// Work with the session file that has not ended.
#[derive(Clone, Copy, Debug)]
struct FileWork {
    action: LastingActionId,
    kind: FileKind,
    /// Nobody waits for it any more, but it can still change the file.
    is_overdue: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileKind {
    Save,
    Reload,
}

#[derive(Clone, Debug)]
struct Controller {
    client: String,
    lease: Lease,
}

// Only this state machine owns the strong reference. A copy of Tuning
// must not keep an old tab in control when the original changes hands.
#[derive(Debug, Default)]
struct ControlPeriod(Arc<()>);

impl Clone for ControlPeriod {
    fn clone(&self) -> Self {
        Self::default()
    }
}

/// Who could edit Live when the web server took its snapshot.
pub struct LiveControl {
    period: Weak<()>,
    lease: Option<Lease>,
    leases: u64,
}

impl LiveControl {
    /// The controller's lease while this snapshot is current. Keep it private
    /// to the server and check it at the point of editing.
    pub fn lease(&self) -> Option<Lease> {
        self.lease.filter(|_| self.period.strong_count() != 0)
    }

    /// Names the current stretch without a controller, starting at zero.
    /// A release always follows a fresh lease, even for the same tab.
    pub fn unclaimed_epoch(&self) -> Option<u64> {
        (self.lease.is_none() && self.period.strong_count() != 0).then_some(self.leases)
    }
}

/// The state machine of Camera Tuning.
///
/// It also is what allows recordings outside of tuning, because a camera that comes
/// back after a fault needs the same proof: its settings were read back and belong to
/// the current revision, and the history is new.
#[derive(Clone, Debug)]
pub struct Tuning {
    run: RunId,
    state: State,
    cameras: CameraState,
    current: Revision,
    draft: RequestedSession,
    saved: RequestedSession,
    /// Why this may not be what the file says now.
    file_unknown: Option<String>,
    /// Why the file could be an older one after a power failure.
    not_synced: Option<String>,
    /// What the session was started with. No revision changes it.
    pulse_width_us: f64,
    limits: Limits,
    /// The settings that were tried in vain and why they cannot work.
    tried: Option<(RequestedSession, Conflict)>,
    controller: Option<Controller>,
    control_period: ControlPeriod,
    leases: u64,
    actions: u64,
    version: u64,
    images: Option<Images>,
    recovery: Option<RecoveryId>,
    file: Option<FileWork>,
    operation: Option<Operation>,
    last_apply: Option<ApplyReport>,
    receipts: Receipts,
    stopping: bool,
}

impl Tuning {
    /// Starts with what was read back when the cameras were opened with `requested`. Like
    /// after a fault, the cameras must have these settings and be able to deliver them.
    ///
    /// Recording is locked out until the returned action is done.
    pub fn new(
        run: RunId,
        requested: RequestedSession,
        trial: &Trial,
        limits: Limits,
    ) -> Result<(Self, CameraAction), Rejected> {
        let applied = judge(&requested, trial, &limits)?;
        let mut tuning = Self {
            run,
            state: State::Unlocked,
            cameras: CameraState::Verified,
            draft: draft_of(&applied, &requested),
            saved: requested.clone(),
            file_unknown: None,
            not_synced: None,
            pulse_width_us: requested.settings().hardware.pulse_width_us,
            current: Revision {
                number: 0,
                requested,
                applied,
            },
            limits,
            tried: None,
            images: None,
            recovery: None,
            controller: None,
            control_period: ControlPeriod::default(),
            leases: 0,
            actions: 0,
            version: 0,
            file: None,
            operation: None,
            last_apply: None,
            receipts: Receipts::default(),
            stopping: false,
        };
        let action = tuning.restart(false);
        Ok((tuning, action))
    }

    /// The settings with which recordings are described.
    pub fn current(&self) -> &Revision {
        &self.current
    }

    /// Whether a recording that was requested at `detected` may start, and with which
    /// revision.
    ///
    /// A request from before the settings were locked never counts, even if it arrives
    /// later.
    pub fn may_record(&self, detected: HostNanos) -> Result<u32, RejectionReason> {
        match self.state {
            _ if self.stopping => Err(RejectionReason::ShuttingDown),
            State::Locked { since } if detected > since => Ok(self.current.number),
            State::Locked { .. }
            | State::Locking {
                after_tuning: false,
                ..
            } => Err(RejectionReason::NotArmed),
            _ => Err(RejectionReason::Tuning),
        }
    }

    /// The target of a pending full-sensor Configure, before its readback.
    /// The same region can already be in use on several cameras.
    pub fn preview_camera(&self) -> Option<CameraName> {
        match self.state {
            State::Changing(Change::Preview(camera), Step::Trying { .. }) => Some(camera),
            _ => None,
        }
    }

    /// The ranges available to the operator for this camera group.
    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    /// Revoked immediately on a claim, takeover, release or stop, even if
    /// the web server cannot publish the new status yet.
    pub fn live_control(&self) -> LiveControl {
        LiveControl {
            period: if self.stopping {
                Weak::new()
            } else {
                Arc::downgrade(&self.control_period.0)
            },
            lease: self.controller.as_ref().map(|tab| tab.lease),
            leases: self.leases,
        }
    }

    pub fn status(&self) -> Status {
        Status {
            version: self.version(),
            phase: match self.state {
                _ if self.stopping => Phase::Stopping,
                State::Locked { .. } => Phase::Locked,
                State::Draining(_) => Phase::Draining,
                State::Unlocked => Phase::Unlocked,
                State::Changing(Change::Apply, _) => Phase::Applying,
                State::Changing(Change::Preview(_), _) => Phase::ChangingPreview,
                State::Locking { .. } => Phase::Locking,
            },
            cameras: self.cameras.clone(),
            controller: self.controller.as_ref().map(|tab| tab.client.clone()),
            revision: self.current.number,
            applied: self.current.applied.tuned_values(),
            rounded: rounded(
                &self.current.requested,
                &self.current.applied,
                self.pulse_width_us,
            ),
            draft: self.draft.tuned_values(),
            saved: self.saved.tuned_values(),
            file: match (&self.file_unknown, &self.not_synced) {
                (Some(reason), _) => FileState::Unknown(reason.clone()),
                (None, Some(reason)) => FileState::NotSynced(reason.clone()),
                (None, None) => FileState::Known,
            },
            has_unapplied_changes: self.has_unapplied_changes(),
            has_unsaved_changes: self.file_unknown.is_some()
                || !self.saved.has_same_settings(&self.current.applied),
            invalid: self.check_draft().err().unwrap_or_default(),
            conflict: self.conflict(),
            waiting_for_input: matches!(self.images, Some(Images::Restart(_)))
                && matches!(
                    self.state,
                    State::Locking {
                        waiting_for_input: true,
                        ..
                    }
                ),
            operation: self.operation.clone(),
            last_apply: self.last_apply.clone(),
        }
    }

    /// Handles a command from the tab `client`. The tab gives each command an identifier
    /// of its own, and repeats it if it sends the command again.
    pub fn command(&mut self, client: &str, operation: &str, command: Command) -> Handled {
        if command.version().run != self.run {
            return self.refuse(RefusalReason::OtherRun, Vec::new());
        }
        match self.receipts.find(client, operation, &command) {
            Some(Known::Same(reply)) => {
                return Handled {
                    reply: Ok(reply),
                    action: None,
                };
            }
            Some(Known::Other) => return self.refuse(RefusalReason::ReusedOperation, Vec::new()),
            None => {}
        }
        let result = match &command {
            Command::Claim { version } => self.claim(client, *version, false),
            Command::TakeOver { version } => self.claim(client, *version, true),
            Command::InControl {
                lease,
                version,
                request,
            } => self
                .check_control(client, *lease, *version)
                .and_then(|()| self.request(client, operation, request))
                .map(|action| (None, action)),
        };
        match result {
            Err((reason, fields)) => self.refuse(reason, fields),
            Ok((lease, action)) => {
                self.version += 1;
                let reply = Accepted {
                    version: self.version(),
                    lease,
                };
                self.receipts.add(client, operation, command, reply);
                Handled {
                    reply: Ok(reply),
                    action,
                }
            }
        }
    }

    fn refuse(&self, reason: RefusalReason, fields: Vec<FieldError>) -> Handled {
        Handled {
            reply: Err(Refusal {
                reason,
                fields,
                version: self.version(),
            }),
            action: None,
        }
    }

    fn claim(
        &mut self,
        client: &str,
        version: Version,
        take_over: bool,
    ) -> Result<(Option<Lease>, Option<Action>), No> {
        let other = self
            .controller
            .as_ref()
            .is_some_and(|tab| tab.client != client);
        if self.stopping {
            return Err(no(RefusalReason::ShuttingDown));
        }
        if version != self.version() {
            return Err(no(RefusalReason::OutdatedVersion));
        }
        if other && !take_over {
            return Err(no(RefusalReason::OtherController));
        }
        self.control_period = ControlPeriod::default();
        self.leases += 1;
        let lease = Lease {
            run: self.run,
            number: self.leases,
        };
        self.controller = Some(Controller {
            client: client.to_owned(),
            lease,
        });
        Ok((Some(lease), None))
    }

    fn check_control(&self, client: &str, lease: Lease, version: Version) -> Result<(), No> {
        let in_control = self
            .controller
            .as_ref()
            .is_some_and(|tab| tab.client == client && tab.lease == lease);
        if !in_control {
            Err(no(RefusalReason::NotInControl))
        } else if version != self.version() {
            Err(no(RefusalReason::OutdatedVersion))
        } else if self.stopping {
            Err(no(RefusalReason::ShuttingDown))
        } else {
            Ok(())
        }
    }

    fn request(&mut self, client: &str, id: &str, request: &Request) -> Result<Option<Action>, No> {
        if *request == Request::Release {
            self.control_period = ControlPeriod::default();
            self.controller = None;
            return Ok(None);
        }
        let running = matches!(self.state, State::Draining(_) | State::Changing(..));
        let needs_file = matches!(request, Request::Save | Request::Reload);
        let waits_for_file = self.file.is_some_and(|file| needs_file || !file.is_overdue);
        if running || waits_for_file {
            return Err(no(RefusalReason::Busy));
        }
        let unlocked = matches!(self.state, State::Unlocked);
        let action = match request {
            Request::Unlock if unlocked => return Err(no(RefusalReason::AlreadyUnlocked)),
            Request::Unlock => {
                let action = self.lasting(LastingTask::Drain);
                self.state = State::Draining(action.id);
                Some(Action::Lasting(action))
            }
            _ if !unlocked => return Err(no(RefusalReason::NotUnlocked)),
            Request::Release => None,
            Request::Stage(values) => {
                self.stage(values)?;
                None
            }
            Request::Copy(camera, _) | Request::Reset(Field::Camera(camera, _))
                if !self.current.applied.settings().cameras.contains_key(camera) =>
            {
                return Err(no(RefusalReason::UnknownCamera));
            }
            Request::Copy(camera, field) => {
                let mut values = self.draft.tuned_values();
                field::copy(&mut values, *camera, *field);
                self.stage(&values)?;
                None
            }
            Request::Reset(field) => {
                let mut values = self.draft.tuned_values();
                field::reset(&mut values, &self.saved.tuned_values(), *field);
                self.stage(&values)?;
                None
            }
            Request::Discard => {
                self.draft = self.unchanged_draft();
                None
            }
            Request::UseSuggestion(kind) => {
                let suggestion = self.suggestion(*kind);
                let suggestion = suggestion.ok_or_else(|| no(RefusalReason::NoSuggestion))?;
                let mut values = self.draft.tuned_values();
                suggestion.put_into(&mut values);
                self.stage(&values)?;
                None
            }
            Request::Apply => Some(Action::Cameras(self.apply()?)),
            Request::EditRegion(camera) => Some(Action::Cameras(self.edit_region(*camera)?)),
            Request::EndRegionEdit => {
                let CameraState::Previewing(camera) = self.cameras else {
                    return Err(no(RefusalReason::NoPreview));
                };
                self.restore(Change::Preview(camera)).map(Action::Cameras)
            }
            Request::Lock => {
                self.require_verified()?;
                self.require_no_changes()?;
                Some(Action::Cameras(self.restart(true)))
            }
            Request::Save => {
                self.require_no_changes()?;
                Some(Action::Lasting(self.use_file(FileKind::Save)))
            }
            Request::Reload => {
                self.require_no_changes()?;
                Some(Action::Lasting(self.use_file(FileKind::Reload)))
            }
        };
        let is_running = action.is_some() && *request != Request::Lock;
        self.operation = Some(Operation {
            client: client.to_owned(),
            id: id.to_owned(),
            name: request.name(),
            state: if is_running {
                OperationState::Running
            } else {
                OperationState::Complete
            },
        });
        Ok(action)
    }

    fn stage(&mut self, values: &TunedValues) -> Result<(), No> {
        let now = self.draft.tuned_values();
        self.draft = check_edit(&self.current.applied, &now, values, &self.limits)
            .map_err(|fields| (RefusalReason::InvalidSettings, fields))?;
        Ok(())
    }

    /// The values of a draft from the session file were not compared with the ranges yet.
    fn check_draft(&self) -> Result<(), Vec<FieldError>> {
        let values = self.draft.tuned_values();
        check_draft(&self.current.applied, &values, &self.limits).map(drop)
    }

    fn apply(&mut self) -> Result<CameraAction, No> {
        self.require_configurable()?;
        if self.cameras == CameraState::Verified && !self.has_unapplied_changes() {
            return Err(no(RefusalReason::NothingToApply));
        }
        let invalid = |fields| (RefusalReason::InvalidSettings, fields);
        self.check_draft().map_err(invalid)?;
        check_exposure(self.draft.settings(), &self.limits)
            .map_err(|conflict| invalid(conflict.errors))?;

        self.last_apply = Some(ApplyReport {
            changes: changes(&self.current.applied, &self.draft),
            result: ApplyResult::Running,
        });
        Ok(self.configure(Change::Apply, self.draft.clone()))
    }

    fn edit_region(&mut self, camera: CameraName) -> Result<CameraAction, No> {
        self.require_configurable()?;
        let applied = &self.current.applied;
        let mut values = applied.tuned_values();
        let selected = values
            .cameras
            .get_mut(&camera)
            .ok_or_else(|| no(RefusalReason::UnknownCamera))?;
        let ranges = self
            .limits
            .cameras
            .get(&camera)
            .ok_or_else(|| no(RefusalReason::UnknownSensorSize))?;
        selected.readout_region = [0.0, 0.0, ranges.width.highest, ranges.height.highest];
        // A whole sensor can take longer to read than the recording region.
        let preview_hz = f64::from(applied.settings().preview.frame_rate_hz);
        let range = self.limits.frame_rate_hz;
        if preview_hz < values.frame_rate_hz {
            values.frame_rate_hz = range.at_most(preview_hz, 0.01).unwrap_or(range.lowest);
        }
        let candidate = check_draft(applied, &values, &self.limits)
            .map_err(|fields| (RefusalReason::InvalidSettings, fields))?;
        Ok(self.configure(Change::Preview(camera), candidate))
    }

    fn configure(&mut self, change: Change, candidate: RequestedSession) -> CameraAction {
        let candidate = Box::new(candidate);
        let action = self.with_cameras(CameraTask::Configure(candidate.clone()));
        self.state = State::Changing(
            change,
            Step::Trying {
                action: action.id,
                candidate,
                before: std::mem::replace(&mut self.cameras, CameraState::Changing),
            },
        );
        action
    }

    /// All accepted recordings are finished. Returns whether this unlocked the settings.
    pub fn drained(&mut self, id: LastingActionId) -> bool {
        let State::Draining(action) = self.state else {
            return false;
        };
        if action != id || self.stopping {
            return false;
        }
        self.state = State::Unlocked;
        self.finish_operation(OperationState::Complete);
        self.version += 1;
        true
    }

    /// The end of [`CameraTask::Configure`].
    pub fn configured(
        &mut self,
        id: CameraActionId,
        trial: Result<Trial, NotStarted>,
    ) -> Option<CameraAction> {
        let State::Changing(change, step) = &self.state else {
            return None;
        };
        let change = *change;
        let next = match step {
            Step::Trying {
                action,
                candidate,
                before,
            } if *action == id => match trial {
                Err(NotStarted(reason)) => {
                    self.cameras = before.clone();
                    self.state = State::Unlocked;
                    match change {
                        Change::Apply => self.fail_apply(ApplyResult::NotStarted(reason)),
                        Change::Preview(_) => self.finish_operation(OperationState::Failed(reason)),
                    }
                    None
                }
                Ok(_) if self.stopping => {
                    self.cannot_verify(STOPPING.to_owned());
                    None
                }
                Ok(trial) => {
                    self.check_candidate(change, RequestedSession::clone(candidate), &trial)
                }
            },
            Step::Restoring {
                action,
                active_preview,
            } if *action == id => {
                let (result, unchanged_preview) = match trial {
                    Ok(trial) => (self.check_current(&trial), None),
                    Err(NotStarted(reason)) => (Err(reason), *active_preview),
                };
                match result {
                    Ok(()) if self.stopping => {
                        self.cannot_verify(STOPPING.to_owned());
                        None
                    }
                    Ok(()) => {
                        let action = self.with_cameras(CameraTask::Resume);
                        self.state = State::Changing(change, Step::Resuming(action.id));
                        Some(action)
                    }
                    Err(reason) => {
                        self.finish_operation(OperationState::Failed(reason.clone()));
                        if let Some(camera) = unchanged_preview
                            && !self.stopping
                        {
                            self.cameras = CameraState::Previewing(camera);
                            self.state = State::Unlocked;
                        } else {
                            self.cannot_verify(reason);
                        }
                        None
                    }
                }
            }
            _ => return None,
        };
        self.version += 1;
        next
    }

    fn check_candidate(
        &mut self,
        change: Change,
        candidate: RequestedSession,
        trial: &Trial,
    ) -> Option<CameraAction> {
        self.images = None;
        let result = judge(&candidate, trial, &self.limits);
        match (change, result) {
            (Change::Apply, Ok(applied)) => Some(self.commit(candidate, applied)),
            (Change::Preview(camera), Ok(applied)) => {
                let action = self.with_cameras(CameraTask::Preview {
                    camera,
                    settings: Box::new(applied),
                });
                self.state = State::Changing(change, Step::StartingPreview(action.id));
                Some(action)
            }
            (Change::Apply, Err(rejected)) => {
                self.tried = (!rejected.conflict.errors.is_empty())
                    .then(|| (candidate, rejected.conflict.clone()));
                self.fail_apply(ApplyResult::Rejected(rejected));
                self.restore(change)
            }
            (Change::Preview(_), Err(rejected)) => {
                self.finish_operation(OperationState::Failed(rejected.to_string()));
                self.restore(change)
            }
        }
    }

    /// The end of [`CameraTask::Preview`]. If images failed, restore the current revision.
    pub fn preview_started(
        &mut self,
        id: CameraActionId,
        result: Result<(), String>,
    ) -> Option<CameraAction> {
        let State::Changing(Change::Preview(camera), Step::StartingPreview(action)) = self.state
        else {
            return None;
        };
        if action != id || self.stopping {
            return None;
        }
        self.version += 1;
        match result {
            Ok(()) => {
                self.cameras = CameraState::Previewing(camera);
                self.state = State::Unlocked;
                self.finish_operation(OperationState::Complete);
                None
            }
            Err(reason) => {
                self.finish_operation(OperationState::Failed(reason));
                self.restore(Change::Preview(camera))
            }
        }
    }

    fn commit(&mut self, requested: RequestedSession, applied: AppliedSession) -> CameraAction {
        let revision = Box::new(Revision {
            number: self.current.number.saturating_add(1),
            requested,
            applied,
        });
        let action = self.with_cameras(CameraTask::Commit(revision.clone()));
        self.state = State::Changing(
            Change::Apply,
            Step::Committing {
                action: action.id,
                revision,
            },
        );
        action
    }

    /// The end of [`CameraTask::Commit`], with the number of the file that was stored. It is
    /// higher than requested if that one was taken.
    pub fn committed(&mut self, id: CameraActionId, stored: Result<u32, String>) -> Committed {
        let State::Changing(Change::Apply, step) = &self.state else {
            return Committed::Ignored;
        };
        let revision = match step {
            Step::Committing { action, revision } if *action == id => revision,
            _ => return Committed::Ignored,
        };
        self.version += 1;
        let stored = stored.and_then(|number| {
            if number >= revision.number {
                Ok(number)
            } else {
                Err(format!("revision {number} exists already"))
            }
        });
        match stored {
            Ok(number) => {
                self.current = Revision {
                    number,
                    ..Revision::clone(revision)
                };
                self.cameras = CameraState::Verified;
                self.draft = self.unchanged_draft();
                self.tried = None;
                self.state = State::Unlocked;
                self.end_apply(ApplyResult::Applied { revision: number });
                self.finish_operation(OperationState::Complete);
                Committed::InEffect
            }
            Err(reason) => {
                self.fail_apply(ApplyResult::NotCommitted(reason));
                match self.restore(Change::Apply) {
                    Some(action) => Committed::TakeBack(action),
                    None => Committed::Ignored,
                }
            }
        }
    }

    /// Gives the cameras the settings of the current revision again.
    fn restore(&mut self, change: Change) -> Option<CameraAction> {
        if self.stopping {
            self.cannot_verify(STOPPING.to_owned());
            return None;
        }
        let action = self.with_cameras(CameraTask::Configure(Box::new(
            self.current.requested.clone(),
        )));
        let active_preview = match std::mem::replace(&mut self.cameras, CameraState::Changing) {
            CameraState::Previewing(camera) => Some(camera),
            _ => None,
        };
        self.state = State::Changing(
            change,
            Step::Restoring {
                action: action.id,
                active_preview,
            },
        );
        Some(action)
    }

    /// The end of [`CameraTask::Resume`].
    pub fn resumed(&mut self, id: CameraActionId, result: Result<(), String>) {
        if matches!(self.state, State::Changing(_, Step::Resuming(action)) if action == id) {
            self.state = State::Unlocked;
            self.finish_operation(match &result {
                Ok(()) => OperationState::Complete,
                Err(reason) => OperationState::Failed(reason.clone()),
            });
        } else if self.images == Some(Images::Resume(id)) {
            self.images = None;
        } else {
            return;
        }
        self.version += 1;
        self.cameras = match result {
            Ok(()) => CameraState::Verified,
            Err(reason) => CameraState::Unverified(reason),
        };
    }

    /// The input is all that is missing before recording is allowed again.
    pub fn waiting_for_input(&mut self, id: CameraActionId) {
        if self.images == Some(Images::Restart(id))
            && let State::Locking {
                waiting_for_input: waiting @ false,
                ..
            } = &mut self.state
        {
            *waiting = true;
            self.version += 1;
        }
    }

    /// The end of [`CameraTask::Restart`]: the history holds only images from after it
    /// began. Returns whether recording is allowed from `now` on.
    pub fn ready(&mut self, id: CameraActionId, now: HostNanos) -> bool {
        if self.images != Some(Images::Restart(id)) {
            return false;
        }
        self.images = None;
        // The operator can have unlocked the settings in the meantime.
        if !matches!(self.state, State::Locking { .. }) || self.cameras != CameraState::Verified {
            return false;
        }
        self.state = State::Locked { since: now };
        self.version += 1;
        true
    }

    /// [`CameraTask::Restart`] failed.
    ///
    /// If an operator locked the settings, they are unlocked again and can be applied.
    /// Otherwise the recorder keeps waiting for its cameras, and only the next recovery
    /// starts the images again. Then this returns true: call [`Self::cameras_lost`] and
    /// try to open the cameras.
    #[must_use = "without another attempt no recording can start"]
    pub fn restart_failed(&mut self, id: CameraActionId, reason: String) -> bool {
        if self.images != Some(Images::Restart(id)) {
            return false;
        }
        self.images = None;
        self.version += 1;
        let cameras = CameraState::Unverified(reason);
        match &mut self.state {
            // The new settings can still be refused before anything is changed.
            State::Changing(_, Step::Trying { before, .. }) => *before = cameras,
            state => {
                if matches!(
                    state,
                    State::Locking {
                        after_tuning: true,
                        ..
                    }
                ) {
                    *state = State::Unlocked;
                }
                self.cameras = cameras;
            }
        }
        matches!(self.state, State::Locking { .. })
    }

    /// The end of [`LastingTask::Save`] or [`LastingTask::Reload`], with what the file says
    /// now. This also counts after [`Self::file_overdue`].
    pub fn file_done(&mut self, id: LastingActionId, result: Result<FileContent, FileProblem>) {
        let Some(FileWork {
            kind, is_overdue, ..
        }) = self.file.take_if(|file| file.action == id)
        else {
            return;
        };
        self.version += 1;
        let state = match result {
            Ok(file) => {
                self.file_unknown = None;
                if kind == FileKind::Save {
                    self.not_synced = file.not_synced;
                }
                self.saved = file.settings;
                // The operator may have changed the draft since then.
                match kind {
                    FileKind::Reload if !is_overdue => self.take_over_saved(),
                    // The work ended without a result, or another program changed the file.
                    FileKind::Save if !self.saved.has_same_settings(&self.current.applied) => {
                        OperationState::Failed(
                            "the session file does not have the applied settings".into(),
                        )
                    }
                    _ => OperationState::Complete,
                }
            }
            Err(FileProblem::AsKnown(reason)) => {
                self.file_unknown = None;
                OperationState::Failed(reason)
            }
            Err(FileProblem::Unknown(reason)) => {
                self.file_unknown = Some(reason.clone());
                if kind == FileKind::Save {
                    self.not_synced = Some(NOT_CONFIRMED.to_owned());
                }
                OperationState::Failed(reason)
            }
        };
        if !is_overdue {
            self.finish_operation(state);
        }
    }

    fn take_over_saved(&mut self) -> OperationState {
        let values = self.saved.tuned_values();
        match self.current.applied.with_tuned_values(&values) {
            Ok(draft) => {
                self.draft = draft;
                OperationState::Complete
            }
            Err(errors) => {
                let errors: Vec<String> = errors.iter().map(ToString::to_string).collect();
                OperationState::Failed(errors.join(", "))
            }
        }
    }

    /// A [`LastingTask::Save`] or [`LastingTask::Reload`] did not end in time, for this
    /// reason. The operator can go on, but neither save nor reload before
    /// [`Self::file_done`], because this one can still replace the file.
    pub fn file_overdue(&mut self, id: LastingActionId, reason: String) {
        let Some(file) = &mut self.file else {
            return;
        };
        if file.action != id || file.is_overdue {
            return;
        }
        file.is_overdue = true;
        self.version += 1;
        self.file_unknown = Some(reason.clone());
        self.finish_operation(OperationState::Failed(reason));
    }

    /// The cameras stopped by themselves or their images cannot be trusted.
    ///
    /// The owner gives up its [`CameraAction`], opens the cameras again with the settings
    /// of [`Self::current`], and reports with the returned identifier. If that fails, or
    /// if another fault comes first, it calls this again for the next attempt. A stopping
    /// recorder does not need its cameras any more.
    pub fn cameras_lost(&mut self, reason: &str) -> Option<RecoveryId> {
        self.version += 1;
        self.images = None;
        let is_locking = |after_tuning| State::Locking {
            after_tuning,
            waiting_for_input: false,
        };
        match &self.state {
            State::Locked { .. } => self.state = is_locking(false),
            State::Locking { after_tuning, .. } => self.state = is_locking(*after_tuning),
            State::Changing(change, step) => {
                match (change, step) {
                    (Change::Apply, Step::Trying { .. } | Step::Committing { .. }) => {
                        self.fail_apply(ApplyResult::CamerasLost(reason.to_owned()))
                    }
                    _ => self.finish_operation(OperationState::Failed(reason.to_owned())),
                }
                self.state = State::Unlocked;
            }
            State::Draining(_) | State::Unlocked => {}
        }
        if self.stopping {
            self.recovery = None;
            self.cameras = CameraState::Unverified(reason.to_owned());
        } else {
            self.recovery = Some(RecoveryId(self.run, self.next_number()));
            self.cameras = CameraState::Recovering;
        }
        self.recovery
    }

    /// The end of one attempt to open the cameras again, with what was read back. The
    /// images are still stopped, and the returned action starts them.
    pub fn recovered(&mut self, id: RecoveryId, trial: &Trial) -> Option<CameraAction> {
        self.recovery.take_if(|recovery| *recovery == id)?;
        self.version += 1;
        if let Err(reason) = self.check_current(trial) {
            self.cameras = CameraState::Unverified(reason);
            return None;
        }
        if let State::Locking { after_tuning, .. } = self.state {
            self.cameras = CameraState::Verified;
            return Some(self.restart(after_tuning));
        }
        // The cameras are not back before they send images.
        let action = self.with_cameras(CameraTask::Resume);
        self.images = Some(Images::Resume(action.id));
        Some(action)
    }

    /// The recorder stops. From now on no recording may start and no command is accepted.
    /// Results of actions that still run can be reported, but need not be.
    pub fn stop(&mut self) {
        self.control_period = ControlPeriod::default();
        self.stopping = true;
        self.version += 1;
        self.images = None;
        self.recovery = None;
        if matches!(self.state, State::Draining(_) | State::Changing(..)) {
            self.finish_operation(OperationState::Cancelled);
        }
        if let State::Changing(Change::Apply, Step::Trying { .. } | Step::Committing { .. }) =
            self.state
        {
            self.end_apply(ApplyResult::Cancelled);
        }
    }

    /// Whether the cameras confirm the settings of the current revision. If so, an older
    /// attempt that says that these cannot work is out of date.
    fn check_current(&mut self, trial: &Trial) -> Result<(), String> {
        let applied = judge(&self.current.requested, trial, &self.limits)
            .map_err(|rejected| rejected.to_string())?;
        if applied.has_same_settings(&self.current.applied) {
            let is_disproved = |(tried, _): &mut (RequestedSession, Conflict)| {
                changes(&self.current.applied, tried).is_empty()
            };
            self.tried.take_if(is_disproved);
            return Ok(());
        }
        Err(format!(
            "the cameras do not have the settings of revision {} again: {}",
            self.current.number,
            differences(&self.current.applied, &applied).join(", ")
        ))
    }

    fn restart(&mut self, after_tuning: bool) -> CameraAction {
        let action = self.with_cameras(CameraTask::Restart);
        self.images = Some(Images::Restart(action.id));
        self.state = State::Locking {
            after_tuning,
            waiting_for_input: false,
        };
        action
    }

    fn use_file(&mut self, kind: FileKind) -> LastingAction {
        let action = self.lasting(match kind {
            FileKind::Save => LastingTask::Save(Box::new(self.current.applied.clone())),
            FileKind::Reload => LastingTask::Reload,
        });
        self.file = Some(FileWork {
            action: action.id,
            kind,
            is_overdue: false,
        });
        action
    }

    fn with_cameras(&mut self, task: CameraTask) -> CameraAction {
        CameraAction {
            id: CameraActionId(self.run, self.next_number()),
            task,
        }
    }

    fn lasting(&mut self, task: LastingTask) -> LastingAction {
        LastingAction {
            id: LastingActionId(self.run, self.next_number()),
            task,
        }
    }

    /// The status version, without constructing a new status on every image.
    pub const fn version(&self) -> Version {
        Version {
            run: self.run,
            number: self.version,
        }
    }

    fn next_number(&mut self) -> u64 {
        self.actions += 1;
        self.actions
    }

    fn cannot_verify(&mut self, reason: String) {
        self.cameras = CameraState::Unverified(reason);
        self.state = State::Unlocked;
    }

    fn end_apply(&mut self, result: ApplyResult) {
        if let Some(report) = &mut self.last_apply {
            report.result = result;
        }
    }

    fn fail_apply(&mut self, result: ApplyResult) {
        self.finish_operation(OperationState::Failed(result.to_string()));
        self.end_apply(result);
    }

    fn finish_operation(&mut self, state: OperationState) {
        // While the recorder stops, a result can still come after the operation was
        // cancelled. Then the result is what counts.
        if let Some(operation) = &mut self.operation
            && matches!(
                operation.state,
                OperationState::Running | OperationState::Cancelled
            )
        {
            operation.state = state;
        }
    }

    fn unchanged_draft(&self) -> RequestedSession {
        draft_of(&self.current.applied, &self.current.requested)
    }

    fn has_unapplied_changes(&self) -> bool {
        !changes(&self.current.applied, &self.draft).is_empty()
    }

    fn require_no_changes(&self) -> Result<(), No> {
        if self.has_unapplied_changes() {
            Err(no(RefusalReason::UnappliedChanges))
        } else {
            Ok(())
        }
    }

    fn require_configurable(&self) -> Result<(), No> {
        // A new trial can bring unverified cameras back.
        if matches!(self.cameras, CameraState::Unverified(_)) {
            return Ok(());
        }
        self.require_verified()
    }

    fn require_verified(&self) -> Result<(), No> {
        match self.cameras {
            CameraState::Verified => Ok(()),
            CameraState::Previewing(_) => Err(no(RefusalReason::PreviewActive)),
            CameraState::Recovering => Err(no(RefusalReason::CamerasRecovering)),
            CameraState::Changing | CameraState::Unverified(_) => {
                Err(no(RefusalReason::NotVerified))
            }
        }
    }

    /// Why the draft cannot work, from its numbers alone or from the last attempt.
    fn conflict(&self) -> Option<Conflict> {
        if let Err(conflict) = check_exposure(self.draft.settings(), &self.limits) {
            return Some(conflict);
        }
        let (tried, conflict) = self.tried.as_ref()?;
        (tried == &self.draft).then(|| conflict.clone())
    }

    fn suggestion(&self, kind: SuggestionKind) -> Option<Suggestion> {
        let suggestions = self.conflict()?.suggestions;
        suggestions.into_iter().find(|one| one.kind() == kind)
    }
}

type No = (RefusalReason, Vec<FieldError>);

fn no(reason: RefusalReason) -> No {
    (reason, Vec::new())
}

/// A draft with the applied settings.
fn draft_of(applied: &AppliedSession, requested: &RequestedSession) -> RequestedSession {
    // Applied settings follow all rules of a session file.
    applied
        .with_tuned_values(&applied.tuned_values())
        .unwrap_or_else(|_| requested.clone())
}

/// The keys with different values, which include those that cannot be tuned.
fn differences(before: &Session, after: &Session) -> Vec<String> {
    let after = after.tables();
    let mut keys = Vec::new();
    for (table, values) in before.tables() {
        for (key, value) in values {
            if after[table].get(key) != Some(&value) {
                keys.push(format!("{table}.{key}"));
            }
        }
    }
    keys
}
