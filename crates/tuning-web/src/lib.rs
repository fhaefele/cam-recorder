//! Settings routes for the shared web server. The session keeps sole ownership of
//! [Tuning]. Call [Owner::service] once per turn, also while draining or recovering.
//! Handle [Service::Action] in the same turn and log [Service::File] before
//! servicing another command. The worker alone accesses the session file.
//!
//! POST /api/tuning takes {client, id, version, lease?, request}. A receipt
//! acknowledges acceptance only. After a lost answer retry the identical body.
//! GET /api/tuning?client=...&id=... includes the matching recent operation, if
//! known. Claims, takeovers and releases finish on acceptance. For Lock, wait
//! for phase Locked before announcing readiness to record.
//!
//! Send `{"edit-region":"camera2"}` to preview one full sensor. Wait for
//! `cameras.state` to be `Previewing` and check `cameras.camera` before drawing
//! the region. Send `"end-region-edit"` to restore the applied settings.
//! The phase is `ChangingPreview` during either transition.

mod files;
mod protocol;

use std::{
    collections::VecDeque,
    io,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        mpsc::{self, Receiver, SyncSender},
    },
    time::{Duration, Instant},
};

use cam_recorder_config::LoadedSession;
use cam_recorder_session_file::Export;
use cam_recorder_tuning::{
    Accepted, Action, LastingTask, LiveControl, Operation, OperationState, Refusal, Status, Tuning,
};
use cam_recorder_web::{Method, Piece, Request, Response};
use files::Work;
pub use files::{FileEvent, FileOutcome};

const TUNING_PATH: &str = "/api/tuning";
const EXPORT_PATH: &str = "/api/tuning/tuned-session.toml";
const CAPACITY: usize = 8;
const WAIT: Duration = Duration::from_millis(500);
type Receipt = Result<Accepted, Refusal>;

struct Message(protocol::Order, SyncSender<Receipt>);

struct Snapshot {
    status: Status,
    control: LiveControl,
    // Downloads share the settings of this revision, even if the disk is stuck.
    export: Arc<String>,
    // Preserve completion across intervening edits. Tuning itself answers retries.
    recent: VecDeque<Arc<Operation>>,
}

type Published = Arc<Mutex<Arc<Snapshot>>>;

#[derive(Clone)]
pub struct Routes {
    owner: Weak<()>,
    session_file: Option<Arc<str>>,
    limits: Arc<serde_json::Value>,
    sender: SyncSender<Message>,
    published: Published,
}

pub struct Owner {
    // Routes check this without keeping the owner alive.
    _lifetime: Arc<()>,
    inbox: Receiver<Message>,
    files: files::Files,
    latest: Arc<Snapshot>,
    published: Published,
    changed: bool,
}

#[derive(Debug, PartialEq)]
#[must_use = "execute camera and drain actions and log file results"]
pub enum Service {
    Action(Action),
    File(FileEvent),
}

/// Pass the file loaded at session start, even if it has since changed on disk.
pub fn connect(tuning: &Tuning, file: LoadedSession) -> io::Result<(Routes, Owner)> {
    let (sender, inbox) = mpsc::sync_channel(CAPACITY);
    let latest = Arc::new(Snapshot {
        status: tuning.status(),
        control: tuning.live_control(),
        export: Arc::new(Export::new(&tuning.current().applied).content),
        recent: VecDeque::new(),
    });
    let published = Arc::new(Mutex::new(latest.clone()));
    let lifetime = Arc::new(());
    let routes = Routes {
        owner: Arc::downgrade(&lifetime),
        // Show only the path the operator opened, without resolving links.
        session_file: file.opened.to_str().map(Arc::from),
        limits: Arc::new(protocol::limits(tuning.limits())),
        sender,
        published: published.clone(),
    };
    let owner = Owner {
        _lifetime: lifetime,
        inbox,
        files: files::Files::start(file)?,
        latest,
        published,
        changed: false,
    };
    Ok((routes, owner))
}

impl Routes {
    /// Check under the Live edit lock, immediately before changing shared state.
    /// Use the client, run and decimal lease number from when the edit was made.
    /// Only edits made while nobody held control may instead send the decimal
    /// `unclaimed_epoch` from that status. A controlled tab must never use it as
    /// a fallback for a missing or expired lease.
    ///
    /// Contention or a delayed status update can temporarily refuse an edit.
    /// A refusal must not be retried under a new lease or unclaimed epoch.
    pub fn may_edit(
        &self,
        client: &str,
        run: &str,
        lease: Option<&str>,
        unclaimed_epoch: Option<&str>,
    ) -> bool {
        if !protocol::valid_name(client) {
            return false;
        }
        let Some(number) = lease.xor(unclaimed_epoch) else {
            return false;
        };
        let Some((run, number)) = protocol::parse_counter(run, number) else {
            return false;
        };
        let Ok(snapshot) = self.published.try_lock() else {
            return false;
        };
        if self.owner.strong_count() == 0 || snapshot.status.version.run != run {
            return false;
        }
        // The owner never waits for this lock. Its last published snapshot
        // can still name an earlier controller after a successful takeover.
        if lease.is_some() {
            snapshot.status.controller.as_deref() == Some(client)
                && snapshot
                    .control
                    .lease()
                    .is_some_and(|held| held.number == number)
        } else {
            snapshot.control.unclaimed_epoch() == Some(number)
        }
    }

    /// Live can accept requests before the recorder has finished connecting
    /// tuning. The recorder publishes None if tuning cannot start.
    pub fn answer_during_startup(
        routes: &OnceLock<Option<Self>>,
        request: &Request,
    ) -> Option<Response> {
        match routes.get() {
            Some(result) => result.as_ref()?.answer(request),
            // Live falls back to 404, which tells the browser to stop polling.
            None => matches!(request.path.as_str(), TUNING_PATH | EXPORT_PATH)
                .then(|| Response::error(503, "camera tuning is starting")),
        }
    }

    /// None leaves the request for another route.
    pub fn answer(&self, request: &Request) -> Option<Response> {
        let response = match (request.path.as_str(), request.method) {
            (TUNING_PATH, Method::Get) => {
                let snapshot = self.published.lock().ok()?.clone();
                let mut status = protocol::status(
                    &snapshot.status,
                    &self.limits,
                    snapshot.control.unclaimed_epoch(),
                );
                status["session_file"] = self.session_file.as_deref().into();
                if let (Some(client), Some(id)) =
                    (request.query.get("client"), request.query.get("id"))
                {
                    let found = snapshot
                        .recent
                        .iter()
                        .find(|op| op.client == client && op.id == id);
                    status["outcome"] = found.map(|op| protocol::operation(op)).into();
                }
                Response::json(&status)
            }
            (TUNING_PATH, Method::Post) => {
                let Some(order) = protocol::parse(&request.body) else {
                    return Some(Response::error(400, "invalid tuning command"));
                };
                self.send(order)
            }
            (EXPORT_PATH, Method::Get) => {
                let content = self.published.lock().ok()?.export.clone();
                Response::new("application/octet-stream", vec![Piece::Shared(content)])
            }
            (TUNING_PATH | EXPORT_PATH, _) => Response::error(405, "method not allowed"),
            _ => return None,
        };
        Some(response)
    }

    fn send(&self, order: protocol::Order) -> Response {
        let (reply, result) = mpsc::sync_channel(1);
        if self.sender.try_send(Message(order, reply)).is_err() {
            return Response::error(503, "tuning request was not queued");
        }
        match result.recv_timeout(WAIT) {
            Ok(value) => Response::json(&protocol::receipt(value)),
            Err(_) => Response::error(
                503,
                "no answer yet, refresh and retry only the same request",
            ),
        }
    }
}

impl Owner {
    /// During shutdown keep servicing outstanding file work until it ends or
    /// the session deadline expires. An overdue save can still replace the file.
    pub fn file_pending(&self) -> bool {
        self.files.pending()
    }

    /// One file notification or at most one browser message. A disconnected
    /// browser does not cancel work that the owner accepted.
    pub fn service(&mut self, tuning: &mut Tuning, now: Instant) -> Option<Service> {
        let file = self.files.service(tuning, now);
        self.publish(tuning);
        if let Some(mut file) = file {
            // Reading the file can succeed even when Tuning cannot stage it.
            if file.outcome == FileOutcome::Reloaded
                && let Some(Operation {
                    state: OperationState::Failed(reason),
                    ..
                }) = &self.latest.status.operation
            {
                file.outcome = FileOutcome::NotStaged(reason.clone());
            }
            return Some(Service::File(file));
        }
        let Message(message, reply) = self.inbox.try_recv().ok()?;
        let handled = tuning.command(&message.client, &message.id, message.command);
        self.publish(tuning);
        let _ = reply.try_send(handled.reply);
        let action = handled.action?;
        let Action::Lasting(order) = action else {
            return Some(Service::Action(action));
        };
        let work = match order.task {
            LastingTask::Drain => return Some(Service::Action(Action::Lasting(order))),
            LastingTask::Save(settings) => Work::Save(settings),
            LastingTask::Reload => Work::Reload,
        };
        self.files
            .submit(order.id, work, message.id, tuning.current().number, now);
        None
    }

    fn publish(&mut self, tuning: &Tuning) {
        if self.latest.status.version != tuning.version() {
            let status = tuning.status();
            let mut recent = self.latest.recent.clone();
            if let Some(op) = &status.operation {
                if recent
                    .front()
                    .is_some_and(|last| last.client == op.client && last.id == op.id)
                {
                    recent.pop_front();
                }
                recent.push_front(Arc::new(op.clone()));
                recent.truncate(128);
            }
            let export = if status.revision == self.latest.status.revision {
                self.latest.export.clone()
            } else {
                Arc::new(Export::new(&tuning.current().applied).content)
            };
            self.latest = Arc::new(Snapshot {
                status,
                control: tuning.live_control(),
                export,
                recent,
            });
            self.changed = true;
        }
        // A reader only clones an Arc under this lock. Even if descheduled
        // there, it cannot delay acquisition. Try again on the next turn.
        if self.changed
            && let Ok(mut published) = self.published.try_lock()
        {
            *published = self.latest.clone();
            self.changed = false;
        }
    }
}

#[cfg(test)]
mod tests;
