//! Who is in control, what state the cameras are in, and when recording is allowed.

use std::fmt;

use cam_recorder_config::{AppliedSession, RequestedSession, TunedValues};
use cam_recorder_events::{HostNanos, RejectionReason};
use cam_recorder_model::CameraName;

use crate::{
    apply::{ApplyReport, ApplyResult, Rejected, Trial, judge},
    field::{self, CameraField, Field, changes},
    limits::{FieldError, Limits, check_draft},
    rate::{Conflict, Suggestion, SuggestionKind, check_exposure},
    receipts::{Known, Receipts},
};

/// Names one stay of a tab in control. An older one is never valid again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Lease(pub u64);

/// Names one [`Action`], so that its late result cannot be taken for that of another.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ActionId(u64);

/// What a browser asks for.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// Take control if nobody has it, or renew it.
    Claim,
    /// Take control, whoever has it.
    TakeOver,
    /// Anything else needs control and knowledge of the current state.
    InControl {
        lease: Lease,
        /// [`Status::version`] as the browser last saw it.
        version: u64,
        request: Request,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    /// Give up control. Everything else stays as it is.
    Release,
    /// Lock recording out and finish the accepted recordings.
    Unlock,
    /// Replace the whole draft.
    Stage(TunedValues),
    /// Copy one setting of a camera to all others in the draft.
    Copy(CameraName, CameraField),
    /// Give one setting of the draft the value from the session file.
    Reset(Field),
    /// Give the draft the applied settings.
    Discard,
    UseSuggestion(SuggestionKind),
    Apply,
    /// Allow recording again, once the history is fresh.
    Lock,
    /// Write the applied settings to the session file.
    Save,
    /// Read the session file into the draft.
    Reload,
}

impl Request {
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Release => "release",
            Self::Unlock => "unlock",
            Self::Stage(_) => "stage",
            Self::Copy(..) => "copy",
            Self::Reset(_) => "reset",
            Self::Discard => "discard",
            Self::UseSuggestion(_) => "use-suggestion",
            Self::Apply => "apply",
            Self::Lock => "lock",
            Self::Save => "save",
            Self::Reload => "reload",
        }
    }
}

/// The reply to a command, and what the owner of the cameras has to do now.
#[derive(Debug)]
#[must_use = "an action that is not done keeps recording locked out"]
pub struct Handled {
    pub reply: Result<Accepted, Refusal>,
    pub action: Option<Action>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Accepted {
    pub version: u64,
    /// The lease for a command that took control.
    pub lease: Option<Lease>,
}

/// The command changed nothing.
#[derive(Clone, Debug, PartialEq)]
pub struct Refusal {
    pub reason: RefusalReason,
    /// The settings that are the reason.
    pub fields: Vec<FieldError>,
    pub version: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RefusalReason {
    /// Another tab is in control. It can be taken over.
    OtherController,
    /// The tab is not in control, or not any more.
    NotInControl,
    /// The state changed since the browser last saw it.
    OutdatedVersion,
    /// A command with the same identifier was different.
    ReusedOperation,
    Busy,
    AlreadyUnlocked,
    NotUnlocked,
    /// The cameras stopped and are being opened again.
    CamerasRecovering,
    /// The settings of the cameras are not known. An Apply is needed.
    NotVerified,
    UnappliedChanges,
    NothingToApply,
    InvalidSettings,
    NoSuggestion,
    ShuttingDown,
}

impl fmt::Display for RefusalReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::OtherController => "another browser tab controls the settings",
            Self::NotInControl => "this browser tab does not control the settings any more",
            Self::OutdatedVersion => "the settings changed in the meantime, look at them again",
            Self::ReusedOperation => "another command had the same identifier",
            Self::Busy => "wait until the last command has finished",
            Self::AlreadyUnlocked => "the settings are unlocked already",
            Self::NotUnlocked => "unlock the settings first",
            Self::CamerasRecovering => "wait until the cameras are back",
            Self::NotVerified => "apply settings first, those of the cameras are not known",
            Self::UnappliedChanges => "apply or discard the changes first",
            Self::NothingToApply => "nothing was changed",
            Self::InvalidSettings => "the settings cannot be used",
            Self::NoSuggestion => "there is no such suggestion for these settings",
            Self::ShuttingDown => "the recorder is stopping",
        })
    }
}

/// Something that the owner of the cameras has to do.
///
/// It reports the end with the method that the [`Task`] names. If the cameras stop by
/// themselves in the meantime, it calls [`Tuning::cameras_lost`] instead and gives the
/// task up.
#[derive(Clone, Debug, PartialEq)]
pub struct Action {
    pub id: ActionId,
    pub task: Task,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Task {
    /// Finish all accepted recordings with their files, then call [`Tuning::drained`].
    Drain,
    /// Stop the images, write these settings to all cameras and the board, read
    /// everything back and call [`Tuning::configured`]. The images stay stopped.
    ///
    /// Before anything is stopped, check whether there is enough memory for them.
    Configure(Box<RequestedSession>),
    /// Store these settings as a new file in the run directory, start live images with
    /// them and call [`Tuning::committed`].
    Commit(Box<Revision>),
    /// Start live images with the settings of the current revision, which the cameras
    /// have again, and call [`Tuning::resumed`].
    Resume,
    /// Start images with an empty history and forget all requests for recordings. Call
    /// [`Tuning::ready`] when the history is full and no key is half read, or
    /// [`Tuning::restart_failed`].
    Restart,
    /// Write these settings to the session file and call [`Tuning::file_done`].
    Save(Box<AppliedSession>),
    /// Read the session file again and call [`Tuning::file_done`].
    Reload,
}

/// What the end of [`Task::Commit`] means.
#[derive(Clone, Debug, PartialEq)]
#[must_use = "settings that are not in effect have to be taken back"]
pub enum Committed {
    /// The settings are now [`Tuning::current`].
    InEffect,
    TakeBack(Action),
    /// The result came too late to matter.
    Ignored,
}

/// Settings that all cameras confirmed.
#[derive(Clone, Debug, PartialEq)]
pub struct Revision {
    /// 0 for those from the start of the session.
    pub number: u32,
    pub requested: RequestedSession,
    pub applied: AppliedSession,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    Save,
    Reload,
}

/// How far tuning is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Recording is possible.
    Locked,
    /// Accepted recordings are being finished.
    Draining,
    Unlocked,
    Applying,
    /// The history is being filled again, or the cameras are not back yet.
    Locking,
}

/// What is known about the settings of the cameras.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CameraState {
    /// They have the settings of the current revision.
    Verified,
    /// An Apply is changing them.
    Changing,
    /// They stopped and are being opened again.
    Recovering,
    /// They are stopped or have other settings, for this reason. An Apply is needed.
    Unverified(String),
}

/// The last command that changed something.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Operation {
    pub client: String,
    pub id: String,
    /// [`Request::name`]
    pub name: &'static str,
    pub state: OperationState,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OperationState {
    Running,
    Complete,
    Failed(String),
    /// The recorder began to stop.
    Cancelled,
}

/// Everything that a page shows.
#[derive(Clone, Debug, PartialEq)]
pub struct Status {
    /// Rises with every change of anything in here.
    pub version: u64,
    pub phase: Phase,
    pub cameras: CameraState,
    /// The tab in control, which may be closed already.
    pub controller: Option<String>,
    pub revision: u32,
    /// The settings of the revision, whatever the cameras have at the moment.
    pub applied: TunedValues,
    pub draft: TunedValues,
    /// What the session file says.
    pub saved: TunedValues,
    pub has_unapplied_changes: bool,
    pub has_unsaved_changes: bool,
    /// Why the draft cannot be applied, as far as it is known.
    pub conflict: Option<Conflict>,
    pub waiting_for_input: bool,
    pub operation: Option<Operation>,
    pub last_apply: Option<ApplyReport>,
}

#[derive(Clone, Debug)]
enum State {
    /// Only [`Tuning::ready`] leads here.
    Locked {
        since: HostNanos,
    },
    Draining(ActionId),
    Unlocked,
    Applying(Step),
    Locking {
        /// `None` until the cameras are back.
        restart: Option<ActionId>,
        after_tuning: bool,
        waiting_for_input: bool,
    },
}

/// The steps of an Apply, each with the action that ends it.
#[derive(Clone, Debug)]
enum Step {
    Trying {
        action: ActionId,
        candidate: Box<RequestedSession>,
        /// What the cameras go back to if nothing was changed.
        before: CameraState,
    },
    Committing {
        action: ActionId,
        revision: Box<Revision>,
    },
    Restoring(ActionId),
    Resuming(ActionId),
}

#[derive(Clone, Debug)]
struct Controller {
    client: String,
    lease: Lease,
}

/// The state machine of Camera Tuning.
///
/// It also is what allows recordings outside of tuning, because a camera that comes
/// back after a fault needs the same proof: its settings were read back and belong to
/// the current revision, and the history is new.
#[derive(Clone, Debug)]
pub struct Tuning {
    state: State,
    cameras: CameraState,
    current: Revision,
    draft: RequestedSession,
    saved: RequestedSession,
    limits: Limits,
    /// The settings that were tried in vain and why they cannot work.
    tried: Option<(RequestedSession, Conflict)>,
    controller: Option<Controller>,
    leases: u64,
    actions: u64,
    version: u64,
    file: Option<(ActionId, FileKind)>,
    operation: Option<Operation>,
    last_apply: Option<ApplyReport>,
    receipts: Receipts,
    stopping: bool,
}

impl Tuning {
    /// Starts with the settings that the cameras confirmed when they were opened.
    ///
    /// Recording is locked out until the returned action is done.
    pub fn new(
        requested: RequestedSession,
        applied: AppliedSession,
        limits: Limits,
    ) -> (Self, Action) {
        let mut tuning = Self {
            state: State::Unlocked,
            cameras: CameraState::Verified,
            draft: draft_of(&applied, &requested),
            saved: requested.clone(),
            current: Revision {
                number: 0,
                requested,
                applied,
            },
            limits,
            tried: None,
            controller: None,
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
        (tuning, action)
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

    pub fn status(&self) -> Status {
        Status {
            version: self.version,
            phase: match self.state {
                State::Locked { .. } => Phase::Locked,
                State::Draining(_) => Phase::Draining,
                State::Unlocked => Phase::Unlocked,
                State::Applying(_) => Phase::Applying,
                State::Locking { .. } => Phase::Locking,
            },
            cameras: self.cameras.clone(),
            controller: self.controller.as_ref().map(|tab| tab.client.clone()),
            revision: self.current.number,
            applied: self.current.applied.tuned_values(),
            draft: self.draft.tuned_values(),
            saved: self.saved.tuned_values(),
            has_unapplied_changes: self.has_unapplied_changes(),
            has_unsaved_changes: !changes(&self.saved, &self.current.applied).is_empty(),
            conflict: self.conflict(),
            waiting_for_input: matches!(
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
            Command::Claim => self.claim(client, false),
            Command::TakeOver => self.claim(client, true),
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
                    version: self.version,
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
                version: self.version,
            }),
            action: None,
        }
    }

    fn claim(
        &mut self,
        client: &str,
        take_over: bool,
    ) -> Result<(Option<Lease>, Option<Action>), No> {
        let other = self
            .controller
            .as_ref()
            .is_some_and(|tab| tab.client != client);
        if self.stopping {
            return Err(no(RefusalReason::ShuttingDown));
        }
        if other && !take_over {
            return Err(no(RefusalReason::OtherController));
        }
        self.leases += 1;
        let lease = Lease(self.leases);
        self.controller = Some(Controller {
            client: client.to_owned(),
            lease,
        });
        Ok((Some(lease), None))
    }

    fn check_control(&self, client: &str, lease: Lease, version: u64) -> Result<(), No> {
        let in_control = self
            .controller
            .as_ref()
            .is_some_and(|tab| tab.client == client && tab.lease == lease);
        if !in_control {
            Err(no(RefusalReason::NotInControl))
        } else if version != self.version {
            Err(no(RefusalReason::OutdatedVersion))
        } else if self.stopping {
            Err(no(RefusalReason::ShuttingDown))
        } else {
            Ok(())
        }
    }

    fn request(&mut self, client: &str, id: &str, request: &Request) -> Result<Option<Action>, No> {
        if *request == Request::Release {
            self.controller = None;
            return Ok(None);
        }
        let running = matches!(self.state, State::Draining(_) | State::Applying(_));
        if running || self.file.is_some() {
            return Err(no(RefusalReason::Busy));
        }
        let unlocked = matches!(self.state, State::Unlocked);
        let action = match request {
            Request::Unlock if unlocked => return Err(no(RefusalReason::AlreadyUnlocked)),
            Request::Unlock => {
                let action = self.action(Task::Drain);
                self.state = State::Draining(action.id);
                Some(action)
            }
            _ if !unlocked => return Err(no(RefusalReason::NotUnlocked)),
            Request::Release => None,
            Request::Stage(values) => {
                self.stage(values)?;
                None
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
            Request::Apply => Some(self.apply()?),
            Request::Lock => {
                self.require_verified()?;
                self.require_no_changes()?;
                Some(self.restart(true))
            }
            Request::Save => {
                self.require_no_changes()?;
                Some(self.use_file(FileKind::Save))
            }
            Request::Reload => {
                self.require_no_changes()?;
                Some(self.use_file(FileKind::Reload))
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
        self.draft = check_draft(&self.current.applied, values, &self.limits)
            .map_err(|fields| (RefusalReason::InvalidSettings, fields))?;
        Ok(())
    }

    fn apply(&mut self) -> Result<Action, No> {
        let verified = self.cameras == CameraState::Verified;
        if self.cameras == CameraState::Recovering {
            return Err(no(RefusalReason::CamerasRecovering));
        }
        if verified && !self.has_unapplied_changes() {
            return Err(no(RefusalReason::NothingToApply));
        }
        // A draft from the session file was not compared with the ranges yet.
        let invalid = |fields| (RefusalReason::InvalidSettings, fields);
        let values = self.draft.tuned_values();
        check_draft(&self.current.applied, &values, &self.limits).map_err(invalid)?;
        check_exposure(self.draft.settings(), &self.limits)
            .map_err(|conflict| invalid(conflict.errors))?;

        let candidate = Box::new(self.draft.clone());
        self.last_apply = Some(ApplyReport {
            changes: changes(&self.current.applied, &candidate),
            result: ApplyResult::Running,
        });
        let action = self.action(Task::Configure(candidate.clone()));
        self.state = State::Applying(Step::Trying {
            action: action.id,
            candidate,
            before: std::mem::replace(&mut self.cameras, CameraState::Changing),
        });
        Ok(action)
    }

    /// All accepted recordings are finished. Returns whether this unlocked the settings.
    pub fn drained(&mut self, id: ActionId) -> bool {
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

    /// The end of [`Task::Configure`]. An error means that nothing was stopped or changed,
    /// for example because there is too little memory. If a camera refused something, the
    /// [`Trial`] says so.
    pub fn configured(&mut self, id: ActionId, trial: Result<Trial, String>) -> Option<Action> {
        let State::Applying(step) = &self.state else {
            return None;
        };
        let next = match step {
            Step::Trying {
                action,
                candidate,
                before,
            } if *action == id => match trial {
                Err(reason) => {
                    self.cameras = before.clone();
                    self.state = State::Unlocked;
                    self.fail_apply(ApplyResult::NotStarted(reason));
                    None
                }
                Ok(_) if self.stopping => {
                    self.cannot_verify("the recorder is stopping".to_owned());
                    self.finish_operation(OperationState::Cancelled);
                    None
                }
                Ok(trial) => {
                    let candidate = RequestedSession::clone(candidate);
                    match judge(&candidate, &trial, &self.limits) {
                        Ok(applied) => Some(self.commit(candidate, applied)),
                        Err(rejected) => {
                            self.tried = (!rejected.conflict.errors.is_empty())
                                .then(|| (candidate, rejected.conflict.clone()));
                            self.fail_apply(ApplyResult::Rejected(rejected));
                            self.restore()
                        }
                    }
                }
            },
            Step::Restoring(action) if *action == id => {
                match trial.and_then(|trial| self.check_current(&trial)) {
                    Ok(()) if self.stopping => {
                        self.cannot_verify("the recorder is stopping".to_owned());
                        None
                    }
                    Ok(()) => {
                        let action = self.action(Task::Resume);
                        self.state = State::Applying(Step::Resuming(action.id));
                        Some(action)
                    }
                    Err(reason) => {
                        self.cannot_verify(reason);
                        None
                    }
                }
            }
            _ => return None,
        };
        self.version += 1;
        next
    }

    fn commit(&mut self, requested: RequestedSession, applied: AppliedSession) -> Action {
        let revision = Box::new(Revision {
            number: self.current.number.saturating_add(1),
            requested,
            applied,
        });
        let action = self.action(Task::Commit(revision.clone()));
        self.state = State::Applying(Step::Committing {
            action: action.id,
            revision,
        });
        action
    }

    /// The end of [`Task::Commit`], with the number of the file that was stored. It is
    /// higher than requested if that one was taken.
    pub fn committed(&mut self, id: ActionId, stored: Result<u32, String>) -> Committed {
        let State::Applying(step) = &self.state else {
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
                match self.restore() {
                    Some(action) => Committed::TakeBack(action),
                    None => Committed::Ignored,
                }
            }
        }
    }

    /// Gives the cameras the settings of the current revision again.
    fn restore(&mut self) -> Option<Action> {
        if self.stopping {
            self.cannot_verify("the recorder is stopping".to_owned());
            return None;
        }
        let action = self.action(Task::Configure(Box::new(self.current.requested.clone())));
        self.state = State::Applying(Step::Restoring(action.id));
        Some(action)
    }

    /// The end of [`Task::Resume`].
    pub fn resumed(&mut self, id: ActionId, result: Result<(), String>) {
        let is_current = matches!(
            &self.state,
            State::Applying(Step::Resuming(action)) if *action == id
        );
        if !is_current {
            return;
        }
        self.version += 1;
        match result {
            Ok(()) => {
                self.cameras = CameraState::Verified;
                self.state = State::Unlocked;
            }
            Err(reason) => self.cannot_verify(reason),
        }
    }

    /// The input is all that is missing before recording is allowed again.
    pub fn waiting_for_input(&mut self, id: ActionId) {
        if let State::Locking {
            restart: Some(action),
            waiting_for_input: waiting @ false,
            ..
        } = &mut self.state
            && *action == id
        {
            *waiting = true;
            self.version += 1;
        }
    }

    /// The end of [`Task::Restart`]: the history holds only images from after it began.
    /// Returns whether recording is allowed from `now` on.
    pub fn ready(&mut self, id: ActionId, now: HostNanos) -> bool {
        let is_current =
            matches!(self.state, State::Locking { restart: Some(action), .. } if action == id);
        if !is_current || self.cameras != CameraState::Verified {
            return false;
        }
        self.state = State::Locked { since: now };
        self.version += 1;
        true
    }

    /// [`Task::Restart`] failed. The operator can apply settings again.
    pub fn restart_failed(&mut self, id: ActionId, reason: String) {
        if matches!(self.state, State::Locking { restart: Some(action), .. } if action == id) {
            self.cannot_verify(reason);
            self.version += 1;
        }
    }

    /// The end of [`Task::Save`] or [`Task::Reload`], with what the file says now.
    pub fn file_done(&mut self, id: ActionId, result: Result<RequestedSession, String>) {
        let Some((_, kind)) = self.file.take_if(|(action, _)| *action == id) else {
            return;
        };
        self.version += 1;
        let result = result.and_then(|saved| {
            if kind == FileKind::Reload {
                let values = saved.tuned_values();
                let draft = self.current.applied.with_tuned_values(&values);
                self.draft = draft.map_err(|errors| {
                    let errors: Vec<String> = errors.iter().map(ToString::to_string).collect();
                    errors.join(", ")
                })?;
            }
            self.saved = saved;
            Ok(())
        });
        self.finish_operation(match result {
            Ok(()) => OperationState::Complete,
            Err(reason) => OperationState::Failed(reason),
        });
    }

    /// The cameras stopped by themselves or their images cannot be trusted. The owner now
    /// opens them again with [`Self::current`] and calls [`Self::recovered`].
    ///
    /// It must have given up every action that concerns the cameras.
    pub fn cameras_lost(&mut self, reason: &str) {
        self.version += 1;
        match &self.state {
            State::Locked { .. } => {
                self.state = State::Locking {
                    restart: None,
                    after_tuning: false,
                    waiting_for_input: false,
                };
            }
            State::Locking { after_tuning, .. } => {
                self.state = State::Locking {
                    restart: None,
                    after_tuning: *after_tuning,
                    waiting_for_input: false,
                };
            }
            State::Applying(step) => {
                let failed_before = matches!(step, Step::Restoring(_) | Step::Resuming(_));
                self.state = State::Unlocked;
                if !failed_before {
                    self.fail_apply(ApplyResult::CamerasLost(reason.to_owned()));
                }
            }
            State::Draining(_) | State::Unlocked => {}
        }
        self.cameras = CameraState::Recovering;
    }

    /// The cameras were opened again with [`Self::current`], or the owner gave up trying.
    ///
    /// While the settings are unlocked, live images must run already. Otherwise the
    /// returned action starts images with a fresh history.
    pub fn recovered(&mut self, trial: Result<Trial, String>) -> Option<Action> {
        if self.cameras != CameraState::Recovering {
            return None;
        }
        self.version += 1;
        let result = trial.and_then(|trial| self.check_current(&trial));
        if let Err(reason) = result {
            self.cameras = CameraState::Unverified(reason);
            return None;
        }
        self.cameras = CameraState::Verified;
        match self.state {
            State::Locking { after_tuning, .. } if !self.stopping => {
                Some(self.restart(after_tuning))
            }
            _ => None,
        }
    }

    /// The recorder stops. From now on no recording may start and no command is accepted.
    /// Results of actions that still run can be reported, but need not be.
    pub fn stop(&mut self) {
        self.stopping = true;
        self.version += 1;
        match &mut self.state {
            State::Draining(_) => self.finish_operation(OperationState::Cancelled),
            State::Locking { restart, .. } => *restart = None,
            _ => {}
        }
    }

    /// Whether the cameras confirm the settings of the current revision.
    fn check_current(&self, trial: &Trial) -> Result<(), String> {
        let applied = judge(&self.current.requested, trial, &self.limits)
            .map_err(|rejected| rejected.to_string())?;
        if applied.canonical_json() == self.current.applied.canonical_json() {
            return Ok(());
        }
        let changed: Vec<String> = changes(&self.current.applied, &applied)
            .iter()
            .map(ToString::to_string)
            .collect();
        Err(format!(
            "the cameras do not have the settings of revision {} again: {}",
            self.current.number,
            changed.join(", ")
        ))
    }

    fn restart(&mut self, after_tuning: bool) -> Action {
        let action = self.action(Task::Restart);
        self.state = State::Locking {
            restart: Some(action.id),
            after_tuning,
            waiting_for_input: false,
        };
        action
    }

    fn use_file(&mut self, kind: FileKind) -> Action {
        let action = self.action(match kind {
            FileKind::Save => Task::Save(Box::new(self.current.applied.clone())),
            FileKind::Reload => Task::Reload,
        });
        self.file = Some((action.id, kind));
        action
    }

    fn action(&mut self, task: Task) -> Action {
        self.actions += 1;
        Action {
            id: ActionId(self.actions),
            task,
        }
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
        if let Some(operation) = &mut self.operation
            && operation.state == OperationState::Running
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

    fn require_verified(&self) -> Result<(), No> {
        match self.cameras {
            CameraState::Verified => Ok(()),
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

impl fmt::Display for Rejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use crate::CameraOutcome as Outcome;
        let mut reasons: Vec<String> = Vec::new();
        for (name, outcome) in &self.cameras {
            match outcome {
                Outcome::Confirmed => {}
                Outcome::Differs(errors) => reasons.extend(errors.iter().map(ToString::to_string)),
                Outcome::Failed(error) => reasons.push(format!("{name}: {error}")),
                Outcome::NotReached => reasons.push(format!("{name} was not set")),
            }
        }
        reasons.extend(self.problem.clone());
        reasons.extend(self.conflict.errors.iter().map(ToString::to_string));
        f.write_str(&reasons.join("; "))
    }
}

impl fmt::Display for ApplyResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Running => f.write_str("the settings are being applied"),
            Self::Applied { revision } => write!(f, "applied as revision {revision}"),
            Self::NotStarted(reason) => write!(f, "nothing was changed: {reason}"),
            Self::Rejected(rejected) => rejected.fmt(f),
            Self::NotCommitted(reason) => {
                write!(f, "the settings could not be put into effect: {reason}")
            }
            Self::CamerasLost(reason) => write!(f, "the cameras stopped: {reason}"),
        }
    }
}
