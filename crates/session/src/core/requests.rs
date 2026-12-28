//! From a Recording Trigger Request to an accepted recording.

use std::{num::NonZeroU64, sync::Arc, time::Duration};

use cam_recorder_events::{
    BoundaryStage, BoundaryUnavailable, Decision, ErrorType, EventBody, EventId, HostNanos,
    RejectionReason, Request, RequestRoute, RequestSource, SegmentRef,
};
use cam_recorder_output::SegmentReservation;
use cam_recorder_requests::{RecordingRequest, RequestSource as Source};
use cam_recorder_segments::{Admission, Commitment, Obstacle, Route, Ticket, TriggerRequest};

use super::{CameraOrder, Core, Disposition, Effect, publication::Recording, since};
use crate::files::FilesOrder;

/// The one request being decided. Its file name and the subsequent drain share a deadline.
pub(crate) struct Pending {
    ticket: Ticket,
    facts: Facts,
    /// Of the orders for its file name and its boundary.
    number: u64,
    admitted: HostNanos,
    name: Option<Result<SegmentReservation, String>>,
    /// The camera process drained the driver after the name was reserved.
    has_boundary: bool,
}

/// What the log repeats about a request.
#[derive(Clone)]
struct Facts {
    source: RequestSource,
    detected: HostNanos,
    configured_input: Arc<str>,
}

impl Core {
    pub(super) fn requested(&mut self, request: RecordingRequest) {
        let recording = &self.plan.revision.settings().recording;
        let (source, configured_input) = match request.source {
            Source::Keyboard if recording.keyboard_enabled => (
                RequestSource::Keyboard,
                recording.keyboard_binding.as_str().into(),
            ),
            Source::FrontGpi0 if recording.front_gpio_enabled => (
                RequestSource::FrontGpi0,
                format!("{}-edge", recording.front_gpio_active_edge.name()).into(),
            ),
            // An input that is not enabled cannot ask for anything.
            Source::Keyboard | Source::FrontGpi0 => return,
        };
        let facts = Facts {
            source,
            detected: HostNanos(request.detected.0),
            configured_input,
        };
        let details = serde_json::to_string(&self.plan.route.details).unwrap_or_default();
        // Without the front input the session is not armed, also not for a key.
        if let Err(reason) = self.may_record(facts.detected) {
            let decision = Decision::Rejected {
                reason,
                limit: None,
                error: None,
            };
            self.log_decision(&facts, self.now, decision);
            return;
        }
        let selector = self
            .selector
            .as_mut()
            .expect("admission requires a selector");
        let request = TriggerRequest {
            source: facts.source.clone(),
            detected_ns: facts.detected,
            configured_input: facts.configured_input.clone(),
            began_while_filling: self.ready_since.is_none_or(|ready| facts.detected < ready),
            route: Some(Route {
                validated: self.plan.route.validated,
                details_json: details.into(),
            }),
        };
        let recording = NonZeroU64::new(selector.next_recording_number());
        match selector.request(request, self.now) {
            Admission::Refused(decision) => self.log_decision(&facts, self.now, decision),
            Admission::Admitted(ticket) => {
                self.asked += 1;
                self.pending = Some(Pending {
                    ticket,
                    facts,
                    number: self.asked,
                    admitted: self.now,
                    name: None,
                    has_boundary: false,
                });
                self.effects.push_back(Effect::Files(FilesOrder::Reserve {
                    request: self.asked,
                    recording: recording.unwrap_or(NonZeroU64::MIN),
                    settings: Arc::clone(&self.plan.revision.applied),
                    run_id: self.plan.run_id,
                }));
            }
        }
    }

    /// Giving up the ticket does not cancel the order on the single directory worker.
    pub(crate) fn reservations_pending(&self) -> bool {
        self.answered != self.asked
    }

    pub(super) fn watch_reservations(&mut self) {
        if self.disposition == Disposition::Recovering
            && let Some(started) = self.reservation_wait_since
            && since(started, self.now) >= self.plan.limits.files
        {
            self.fail(
                ErrorType::Timeout,
                "The run directory worker did not answer all recording filename requests during recovery.".into(),
            );
        }
    }

    pub(super) fn reserved(&mut self, request: u64, name: Result<SegmentReservation, String>) {
        // Check the deadline even if the answer is the first event after it.
        self.watch_reservations();
        self.answered += 1;
        if !self.reservations_pending() {
            self.reservation_wait_since = None;
        }
        let Some(pending) = self.pending.as_mut().filter(|p| p.number == request) else {
            self.release_name(name.ok());
            return;
        };
        // Groups can accumulate in the driver while the disk looks for a name.
        if name.is_ok() {
            self.effects
                .push_back(Effect::Cameras(CameraOrder::FindBoundary(request)));
        }
        pending.name = Some(name);
    }

    fn release_name(&mut self, name: Option<SegmentReservation>) {
        if let Some(name) = name {
            let order = FilesOrder::Release(name);
            self.effects.push_back(Effect::Files(order));
        }
    }

    pub(super) fn boundary_found(&mut self, request: u64) {
        // An answer to an earlier request says nothing about this one.
        if let Some(pending) = &mut self.pending {
            pending.has_boundary |= pending.number == request;
        }
    }

    pub fn is_deciding(&self) -> bool {
        self.pending.is_some()
    }

    /// Accepts the request if it can be. Every image that had arrived was observed, so the
    /// newest group is the boundary.
    pub(super) fn decide_pending(&mut self) {
        let is_ready = |pending: &mut Pending| match &pending.name {
            Some(Ok(_)) => pending.has_boundary,
            Some(Err(_)) => true,
            None => false,
        };
        let Some(pending) = self.pending.take_if(is_ready) else {
            return;
        };
        if let Err(reason) = self.may_record(pending.facts.detected) {
            self.release_name(pending.name.and_then(Result::ok));
            let obstacle = if reason == RejectionReason::Tuning {
                Obstacle::Tuning
            } else {
                Obstacle::ShuttingDown
            };
            self.refuse(pending.ticket, &pending.facts, obstacle);
            return;
        }
        match pending.name {
            Some(Ok(name)) => {
                self.commit(pending.ticket, pending.facts, pending.admitted, name);
            }
            Some(Err(error)) => {
                let obstacle = Obstacle::FilenameUnavailable(error);
                self.refuse(pending.ticket, &pending.facts, obstacle);
            }
            None => unreachable!("a decision requires a reservation answer"),
        }
    }

    fn commit(
        &mut self,
        ticket: Ticket,
        facts: Facts,
        decided_ns: HostNanos,
        name: SegmentReservation,
    ) {
        let path = name.path().to_string_lossy().into_owned();
        let boundary = self
            .selector
            .as_ref()
            .and_then(|selector| selector.boundary());
        let (Some(boundary), Ok(event_id)) = (boundary, EventId::new(path)) else {
            self.release_name(Some(name));
            self.boundary_unavailable(ticket, &facts, "the last images are not complete");
            return;
        };
        let segment = SegmentRef {
            event_id,
            capture_acquisition_index: self.acquisition,
            configuration_revision: self.plan.revision.number,
        };
        let commitment = Commitment {
            boundary_group: boundary.group.clone(),
            segment: segment.clone(),
            decided_ns,
            committed_ns: self.now,
        };
        let Some(selector) = &mut self.selector else {
            return;
        };
        let number = selector.next_recording_number();
        let Ok(decision) = selector.commit(ticket, commitment) else {
            // The ticket is from this selector.
            return;
        };
        if let Decision::Rejected { .. } = decision {
            self.release_name(Some(name));
            self.log_decision(&facts, self.now, decision);
            return;
        }
        let record = Arc::clone(&self.plan.revision.record);
        let recording = Recording::new(number, segment.clone(), name, record, self.now);
        self.recordings.push(recording);
        self.show_state();
        self.log_decision(&facts, decided_ns, decision);
        self.acknowledge(segment);
    }

    /// Admission closed before the boundary was committed.
    pub(super) fn refuse_pending(&mut self) {
        if let Some(pending) = self.pending.take() {
            self.release_name(pending.name.and_then(Result::ok));
            let obstacle = if self.gate.tuning() && !self.is_stopping() {
                Obstacle::Tuning
            } else {
                Obstacle::ShuttingDown
            };
            self.refuse(pending.ticket, &pending.facts, obstacle);
        }
    }

    /// Gives up a request that has waited too long.
    pub(super) fn expire_pending(&mut self) {
        let limit = self.plan.revision.settings().recording.boundary_timeout_ms;
        let limit = Duration::try_from_secs_f64(limit / 1000.0).unwrap_or(Duration::MAX);
        let limit = u64::try_from(limit.as_nanos()).unwrap_or(u64::MAX);
        let now = self.now.0;
        let is_late = |pending: &mut Pending| now.saturating_sub(pending.admitted.0) > limit;
        let Some(pending) = self.pending.take_if(is_late) else {
            return;
        };
        match pending.name {
            Some(name) => {
                self.release_name(name.ok());
                let reason = "the camera process did not send the last images in time";
                self.boundary_unavailable(pending.ticket, &pending.facts, reason);
            }
            None => {
                let error = "the disk did not answer in time".into();
                let obstacle = Obstacle::FilenameUnavailable(error);
                self.refuse(pending.ticket, &pending.facts, obstacle);
            }
        }
    }

    fn boundary_unavailable(&mut self, ticket: Ticket, facts: &Facts, reason: &str) {
        self.log(EventBody::BoundaryUnavailable(BoundaryUnavailable {
            source: facts.source.clone(),
            stage: BoundaryStage::DrainToStableBoundary,
            error_type: ErrorType::Timeout,
            message: reason.into(),
        }));
        self.refuse(ticket, facts, Obstacle::BoundaryUnavailable);
    }

    fn refuse(&mut self, ticket: Ticket, facts: &Facts, obstacle: Obstacle) {
        let now = self.now;
        let selector = self.selector.as_mut();
        // The ticket is from this selector.
        if let Some(Ok(decision)) = selector.map(|selector| selector.refuse(ticket, obstacle, now))
        {
            self.log_decision(facts, now, decision);
        }
    }

    fn log_decision(&mut self, facts: &Facts, decided: HostNanos, decision: Decision) {
        if let Decision::Rejected { .. } = decision {
            self.summary.rejected += 1;
        }
        let capacity = self.capacity();
        self.log(EventBody::Request(Box::new(Request {
            source: facts.source.clone(),
            detected_ns: facts.detected,
            configured_input: facts.configured_input.to_string(),
            decision_timestamp_ns: decided,
            capacity,
            route: RequestRoute::AsAnnounced,
            decision,
        })));
    }
}
