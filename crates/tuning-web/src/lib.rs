//! Settings routes for the shared web server. The session keeps sole ownership of
//! [Tuning]. Call [Owner::service] once per turn, also while draining or recovering.
//! Do its returned camera or drain action in the same turn. File work is internal.
//!
//! POST /api/tuning takes {client, id, version, lease?, request}. A receipt
//! acknowledges acceptance only. After a lost answer retry the identical body.
//! GET /api/tuning?client=...&id=... includes the matching recent operation, if
//! known. Claims, takeovers and releases finish on acceptance. For Lock, wait
//! for phase Locked before announcing readiness to record.

mod files;
mod protocol;

use std::{
    collections::VecDeque,
    io,
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, SyncSender},
    },
    time::{Duration, Instant},
};

use cam_recorder_config::LoadedSession;
use cam_recorder_session_file::Export;
use cam_recorder_tuning::{Accepted, Action, LastingTask, Operation, Refusal, Status, Tuning};
use cam_recorder_web::{Method, Request, Response};
use files::Work;

const CAPACITY: usize = 8;
const WAIT: Duration = Duration::from_millis(500);
type Receipt = Result<Accepted, Refusal>;

enum Message {
    Command(protocol::Order, SyncSender<Receipt>),
    Export(SyncSender<Export>),
}

struct Snapshot {
    status: Status,
    // Preserve completion across intervening edits. Tuning itself answers retries.
    recent: VecDeque<Arc<Operation>>,
}

type Published = Arc<Mutex<Arc<Snapshot>>>;

#[derive(Clone)]
pub struct Routes {
    limits: Arc<serde_json::Value>,
    sender: SyncSender<Message>,
    published: Published,
}

pub struct Owner {
    inbox: Receiver<Message>,
    files: files::Files,
    latest: Arc<Snapshot>,
    published: Published,
    changed: bool,
}

/// Pass the file loaded at session start, even if it has since changed on disk.
pub fn connect(tuning: &Tuning, file: LoadedSession) -> io::Result<(Routes, Owner)> {
    let (sender, inbox) = mpsc::sync_channel(CAPACITY);
    let latest = Arc::new(Snapshot {
        status: tuning.status(),
        recent: VecDeque::new(),
    });
    let published = Arc::new(Mutex::new(latest.clone()));
    let routes = Routes {
        limits: Arc::new(protocol::limits(tuning.limits())),
        sender,
        published: published.clone(),
    };
    let owner = Owner {
        inbox,
        files: files::Files::start(file)?,
        latest,
        published,
        changed: false,
    };
    Ok((routes, owner))
}

impl Routes {
    /// None leaves the request for another route.
    pub fn answer(&self, request: &Request) -> Option<Response> {
        let response = match (request.path.as_str(), request.method) {
            ("/api/tuning", Method::Get) => {
                let snapshot = self.published.lock().ok()?.clone();
                let mut status = protocol::status(&snapshot.status, &self.limits);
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
            ("/api/tuning", Method::Post) => {
                let Some(order) = protocol::parse(&request.body) else {
                    return Some(Response::error(400, "invalid tuning command"));
                };
                self.send(
                    |reply| Message::Command(order, reply),
                    |reply| Response::json(&protocol::receipt(reply)),
                )
            }
            ("/api/tuning/tuned-session.toml", Method::Get) => self.send(Message::Export, |file| {
                Response::new(
                    "application/octet-stream",
                    vec![file.content.into_bytes().into()],
                )
            }),
            ("/api/tuning" | "/api/tuning/tuned-session.toml", _) => {
                Response::error(405, "method not allowed")
            }
            _ => return None,
        };
        Some(response)
    }

    fn send<T>(
        &self,
        message: impl FnOnce(SyncSender<T>) -> Message,
        answer: impl FnOnce(T) -> Response,
    ) -> Response {
        let (reply, result) = mpsc::sync_channel(1);
        if self.sender.try_send(message(reply)).is_err() {
            return Response::error(503, "tuning request was not queued");
        }
        match result.recv_timeout(WAIT) {
            Ok(value) => answer(value),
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
        self.files.pending.is_some()
    }

    /// At most one file result and one browser message. A disconnected browser
    /// does not cancel work that the owner accepted.
    pub fn service(&mut self, tuning: &mut Tuning, now: Instant) -> Option<Action> {
        self.files.service(tuning, now);
        self.publish(tuning);
        let (order, reply) = match self.inbox.try_recv().ok()? {
            Message::Command(order, reply) => (order, reply),
            Message::Export(reply) => {
                self.files.export(tuning, reply);
                return None;
            }
        };
        let handled = tuning.command(&order.client, &order.id, order.command);
        self.publish(tuning);
        let _ = reply.try_send(handled.reply);
        let action = handled.action?;
        let Action::Lasting(order) = action else {
            return Some(action);
        };
        let work = match order.task {
            LastingTask::Drain => return Some(Action::Lasting(order)),
            LastingTask::Save(settings) => Work::Save(settings),
            LastingTask::Reload => Work::Reload,
        };
        self.files.submit(order.id, work, now);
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
            self.latest = Arc::new(Snapshot { status, recent });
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
