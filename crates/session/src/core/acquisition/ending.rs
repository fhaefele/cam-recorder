//! The end of an acquisition: its last counts, and what they say about the recordings.

use std::collections::BTreeMap;

use cam_recorder_camera_protocol::{BoundaryReading, CameraError, CaptureEnd};
use cam_recorder_events::{
    AcquisitionStopped, ErrorType, EventBody, Fault, FaultEvidence, FrameIdSource, Lifecycle,
    LifecycleState, RequestGate, SkippedFrameTriggers, StopReason,
};
use cam_recorder_segments::NoFinalCounts;
use cam_recorder_timing::QuietBoundary;

use super::{Phase, acquisition_error, lost_images};
use crate::{
    core::{Closed, Core, Disposition, Problem, faults::Found},
    counters::events_since,
    resources,
};

impl Core {
    pub(super) fn stopped(&mut self, result: Result<Box<CaptureEnd>, CameraError>) {
        self.capture.resources = Some(resources::read(&self.processes));
        if self.capture.phase != Phase::Stopping {
            return;
        }
        match result {
            Ok(end) => {
                if let Err(error) = end
                    .triggers_stopped
                    .as_ref()
                    .and(end.acquisition_stopped.as_ref())
                {
                    if self.managed {
                        self.fail(ErrorType::Hardware, format!("Camera stop failed: {error}"));
                    }
                    self.shorten_pulse();
                }
                self.capture_ended(&end);
                if let Err(error) = &end.acquisition_stopped {
                    // Closing the cameras is the next step anyway, and it tries this again.
                    let notice = format!("The cameras could not be stopped as usual: {error}");
                    self.notices.push(notice);
                }
                self.show_stop(&end.triggers_stopped);
                self.wait_for_links();
            }
            // There was nothing to stop, because the start had failed.
            Err(error) => {
                self.capture.early.clear();
                if self.managed {
                    self.fail(ErrorType::Hardware, error.to_string());
                }
                self.end_acquisition(Err(error.to_string()), Vec::new());
            }
        }
    }

    fn show_stop(&mut self, triggers_stopped: &Result<(), CameraError>) {
        let state = match triggers_stopped {
            Ok(()) => LifecycleState::FrameTriggersStopped,
            Err(error) => {
                let notice = format!("The Frame Triggers could not be stopped: {error}");
                self.notices.push(notice);
                LifecycleState::FrameTriggerStopFailed
            }
        };
        self.capture.triggers_stopped = triggers_stopped.is_ok().then_some(true);
        self.log(EventBody::Lifecycle(Lifecycle {
            state,
            request_gate: Some(RequestGate::Closed),
        }));
    }

    /// Judges what the pulses, the images and the board have counted.
    fn capture_ended(&mut self, end: &CaptureEnd) {
        self.capture.early.clear();
        if !self.capture.selecting {
            self.capture.phase = Phase::Ended;
            return;
        }
        let mut found = Vec::new();
        let unread = if end.has_last_counters {
            self.capture.counters.unread(&self.cameras)
        } else {
            Some("the counters of the board".into())
        };
        if let Some(unread) = unread {
            let reason = format!("{unread} could not be read after the last image");
            let fault = acquisition_error(reason, ErrorType::Timeout);
            found.push(Found::from_group(fault, self.capture.counted_groups()));
        }
        found.extend(self.unseen_losses(end));
        self.capture.queued = self.queued(&end.boundaries.later);
        let counts = self.quiet_boundary(&end.boundaries);
        if let (Ok((_, pulses)), Some(_)) = (&counts, &self.selector) {
            found.extend(self.compare_with_pulses(*pulses, end));
        }
        self.end_acquisition(counts.map(|(boundary, _)| boundary), found);
    }

    /// Everything that was not proven until now is decided by the counts.
    fn end_acquisition(&mut self, counts: Result<QuietBoundary, String>, mut found: Vec<Found>) {
        self.capture.phase = Phase::Ended;
        let capture = self.capture.id;
        if !self.capture.selecting {
            return;
        }
        let Some(selector) = &mut self.selector else {
            return;
        };
        // The selector can settle a recording from earlier proof even when
        // the final counts are missing. That is not clearance to tune.
        let replacing = matches!(self.disposition, Disposition::Replacing(_));
        let next = selector.received_groups();
        if replacing && let Err(reason) = &counts {
            let fault = acquisition_error(
                format!("Cannot change capture because {reason}"),
                ErrorType::Timeout,
            );
            found.push(Found::from_group(fault, next));
        }
        let counts = counts.map_err(|error| NoFinalCounts::Failed { capture, error });
        match selector.end_acquisition(counts, self.now) {
            Ok(fault) => found.extend(fault.map(Found::applied)),
            // Without counts nothing can be refused.
            Err(error) => {
                let error = error.to_string();
                if replacing {
                    let fault = acquisition_error(
                        format!("The final counts were refused: {error}"),
                        ErrorType::Acquisition,
                    );
                    found.push(Found::from_group(fault, next));
                }
                let counts = NoFinalCounts::Failed { capture, error };
                let _ = selector.end_acquisition(Err(counts), self.now);
            }
        }
        self.found(found);
    }

    /// Images that the driver lost and that no gap in the numbers has shown, because no image
    /// followed or because the driver did not number them.
    fn unseen_losses(&mut self, end: &CaptureEnd) -> Vec<Found> {
        let first_group = self.received_groups();
        let deliveries = &mut self.capture.deliveries;
        let mut found = Vec::new();
        for (index, name) in self.cameras.names.iter().enumerate() {
            // Without the count of the end, the last image tells what is known at least.
            let known = &deliveries.discarded[index];
            let lost = match end.lost.get(name) {
                Some(Ok(lost)) => lost.max(known),
                _ => known,
            };
            let unseen = lost.saturating_sub(deliveries.gaps[index]);
            if unseen == 0 {
                continue;
            }
            deliveries.losses[index] += unseen;
            let reason = if unseen > lost.saturating_sub(deliveries.discarded[index]) {
                "the driver lost images without a gap in their numbers"
            } else {
                "images were lost after the last one that arrived"
            };
            let fault = lost_images(
                &self.cameras.ids[index],
                reason,
                unseen,
                deliveries.numbers[index],
            );
            found.push(Found::from_group(fault, first_group));
        }
        found
    }

    fn queued(&self, reading: &BoundaryReading) -> Result<BTreeMap<String, u64>, String> {
        let boundary = self.boundary(reading)?;
        let queued = boundary.cameras.iter().map(|camera| camera.queued);
        Ok(self.cameras.by_id(queued))
    }

    /// The cameras that did not answer every pulse. The comparison of the selector finds
    /// this too, but it does not say which one it was and what to do about it.
    ///
    /// A missing answer alone proves no loss, because the image can have come all the same. So
    /// the notice about it waits until it is known that none of that camera is missing.
    fn compare_with_pulses(&mut self, pulses: u64, end: &CaptureEnd) -> Vec<Found> {
        let received = &end.boundaries.later.cameras;
        let discarded = self.capture.deliveries.discarded.iter();
        let names = self.cameras.names.iter().zip(discarded);
        let delivered: Vec<u64> = names
            .map(|(name, &discarded)| {
                let lost = end.lost.get(name).and_then(|lost| lost.as_ref().ok());
                let received = received.get(name).map_or(0, |counts| counts.received);
                received + lost.copied().unwrap_or(discarded)
            })
            .collect();
        let most = delivered.iter().copied().max().unwrap_or(0);
        let generated = events_since(self.capture.pulses_before, pulses, most);
        let mut found = Vec::new();
        for (index, delivered) in delivered.into_iter().enumerate() {
            let id = &self.cameras.ids[index];
            let misses_answers = self.capture.counters.misses_answers(index);
            if delivered >= generated {
                if misses_answers && self.capture.deliveries.losses[index] == 0 {
                    self.acquisition_notice(format!(
                        "Camera {id} did not confirm every Frame Trigger, but every image of it \
                         came. Check its cable, connector and port."
                    ));
                }
                continue;
            }
            let advice = if misses_answers {
                format!("Check cable, connector and port of camera {id}.")
            } else {
                format!(
                    "Camera {id} was not ready for the trigger. Use a shorter exposure or a \
                     lower rate."
                )
            };
            // The selector knows better which recordings this concerns.
            found.push(Found::explained(Fault {
                reason: format!(
                    "camera {id} delivered {delivered} images for {generated} Frame Triggers. \
                     {advice}"
                ),
                evidence: FaultEvidence::SkippedFrameTriggers(SkippedFrameTriggers {
                    camera_id: id.clone(),
                    generated_frame_triggers: generated,
                    delivered_frames: delivered,
                }),
            }));
        }
        found
    }

    /// The camera process does not answer any more. What it had sent decides about the
    /// recordings, so nothing is judged before all of it was read.
    pub(in crate::core) fn capture_lost(&mut self, reason: &str, delivery: bool) {
        if self.can_recover() && delivery && self.capture.phase == Phase::Running {
            self.disposition = Disposition::Recovering;
            self.ready_since = None;
        } else if self.managed && !(delivery && self.capture.phase == Phase::Running) {
            self.fail(ErrorType::Hardware, reason.to_owned());
        } else {
            self.close_gate();
        }
        self.capture
            .lost
            .get_or_insert_with(|| (self.now, reason.to_owned()));
    }

    pub(in crate::core) fn capture_closed(&mut self, closed: Closed) {
        let reason = self.capture.lost.clone().map(|(_, reason)| reason);
        if !self.capture.has_ended() {
            let reason = reason.unwrap_or_else(|| "the cameras were closed too early".into());
            // Without the start nobody knows what these belong to.
            self.capture.early.clear();
            let fault = acquisition_error(reason.clone(), ErrorType::Hardware);
            let fault = Found::from_group(fault, self.capture.counted_groups());
            self.capture.phase = Phase::Ended;
            // The fault has to come first, because an end can prove a recording.
            self.found(vec![fault]);
            // Nobody could tell the camera process to stop, but its images have ended. Without
            // this the comparison would wait for more of them.
            if let Some(selector) = self.selector.as_mut().filter(|_| self.capture.selecting) {
                selector.stop_generator(self.now, || ());
            }
            self.end_acquisition(Err(reason), Vec::new());
        } else if let Some(reason) = reason {
            self.request_shutdown(StopReason::IntegrityFault);
            self.fail(
                ErrorType::Hardware,
                format!("The cameras could not be closed as usual: {reason}"),
            );
        }
        if !matches!(
            self.disposition,
            Disposition::Recovering | Disposition::Replacing(_)
        ) {
            self.close_gate();
        }
        self.refuse_pending();
        self.end_pulse(&closed);
        self.log_acquisition_stopped(&closed);
        self.set_outputs(closed);
    }

    pub(in crate::core) fn set_outputs(&mut self, closed: Closed) {
        if !closed.is_safe() {
            self.close_gate();
            self.outputs_unsafe();
        }
        self.closed = Some(closed);
    }

    /// This comes before any other problem, because somebody has to look at the hardware.
    fn outputs_unsafe(&mut self) {
        let mut message = "Nobody knows whether the outputs of the board are off. The Frame \
                           Triggers can still run, and the acknowledgement output can still be \
                           high. Check them before you go on."
            .to_owned();
        if let Some(earlier) = &self.problem {
            message += &format!(" This happened before: {}", earlier.message);
        }
        let kind = ErrorType::Hardware;
        self.problem = Some(Problem { kind, message });
        // No advice about lost images takes its place.
        self.fault_needs_advice = false;
    }

    pub(in crate::core) fn log_acquisition_stopped(&mut self, closed: &Closed) {
        // Even a zero-frame timing carries the configured rate. A candidate
        // that never started may have a different rate from the last revision.
        let camera_timing = if self.unconfirmed_restart() {
            BTreeMap::new()
        } else {
            self.capture.deliveries.timings(&self.cameras)
        };
        let capture = &mut self.capture;
        let mut transport_counters = capture.counters.last(&self.cameras);
        // Link diagnostics alone cannot stand in for a missing board report.
        let has_counters = transport_counters.is_some();
        for (id, rises) in std::mem::take(&mut capture.link_rises) {
            let counters = transport_counters
                .get_or_insert_default()
                .entry(id)
                .or_default();
            counters.raw_diagnostics.extend(rises);
        }
        let resources = capture.resources.clone();
        let ids = &self.cameras.ids;
        let numbers = ids.iter().zip(&capture.deliveries.numbers);
        let source = |id: &String| (id.clone(), FrameIdSource::SdkDmaNumber);
        let stopped = AcquisitionStopped {
            frame_triggers_stopped: capture.triggers_stopped.or(closed.frame_triggers_stopped),
            preallocated_image_bytes: self.pool_bytes,
            camera_timing,
            capture_timeout_ms: self.cameras.deadline.as_millis() as u64,
            frame_ids: numbers
                .filter_map(|(id, number)| Some((id.clone(), (*number)?)))
                .collect(),
            frame_id_sources: ids.iter().map(source).collect(),
            trigger_eligible: false,
            observed_counts: self
                .cameras
                .by_id(capture.deliveries.counts.iter().copied()),
            observation_losses: capture.deliveries.losses.iter().sum(),
            outstanding_segments: self.recordings.len() as u64,
            transport_counters,
            transport_counter_error: (!has_counters)
                .then(|| "the counters of the board were not read".into()),
            integrity_faults: self.faults.clone(),
            preview_failure_message: self.preview_failure_message.clone(),
            ready_frame_counts: capture.queued.clone().ok(),
            ready_frame_count_error: capture.queued.clone().err(),
            resources: resources.unwrap_or_else(|| resources::read(&self.processes)),
        };
        self.log(EventBody::AcquisitionStopped(Box::new(stopped)));
    }
}
