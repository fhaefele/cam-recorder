//! The pulse on the acknowledgement output.

use std::{mem, time::Duration};

use cam_recorder_camera_protocol::{CameraError, SwitchError, Switched};
use cam_recorder_events::{
    Acknowledgement, AcknowledgementPhase, EventBody, HostNanos, SegmentRef,
};
use cam_recorder_segments::OutputSwitch;

use super::{CameraOrder, Core, Effect};

/// The acknowledgement of the newest recording, until the output is low again.
#[derive(Debug)]
pub(crate) enum Pulse {
    Idle,
    /// The cameras were asked to raise the output.
    Raising(SegmentRef),
    High(SegmentRef, OutputSwitch),
}

impl Pulse {
    pub fn is_idle(&self) -> bool {
        matches!(self, Self::Idle)
    }
}

/// Without a switch report the file records zero for both times.
fn failed_switch(failure: String) -> OutputSwitch {
    OutputSwitch {
        started_ns: HostNanos(0),
        completed_ns: HostNanos(0),
        failure: Some(failure),
    }
}

impl Core {
    /// The boundary of the recording is committed and its acceptance is logged.
    pub(super) fn acknowledge(&mut self, segment: SegmentRef) {
        let recording = &self.plan.revision.settings().recording;
        let length = recording.acknowledgement_pulse_ms / 1000.0;
        let length = Duration::try_from_secs_f64(length).unwrap_or_default();
        self.pulse = Pulse::Raising(segment);
        let order = CameraOrder::RaiseAcknowledgement(length);
        self.effects.push_back(Effect::Cameras(order));
    }

    pub(super) fn raised(&mut self, result: Result<Switched, SwitchError>) {
        let Pulse::Raising(segment) = &self.pulse else {
            return;
        };
        let segment = segment.clone();
        let is_over = result.as_ref().is_err_and(SwitchError::was_refused);
        let high = Self::switch(result);
        if let Some(selector) = &mut self.selector {
            // It waits for this, because the segment was the last that it accepted.
            let _ = selector.acknowledged_high(high.clone());
        }
        self.log_pulse(&segment, AcknowledgementPhase::CommandIssued, &high, None);
        let refused = is_over.then(|| high.clone());
        self.pulse = Pulse::High(segment, high);
        if let Some(refused) = refused {
            self.lowered_with(refused);
        }
    }

    pub(super) fn lowered(&mut self, result: Result<Switched, SwitchError>) {
        let low = Self::switch(result);
        self.lowered_with(low);
    }

    fn lowered_with(&mut self, low: OutputSwitch) {
        let (segment, high) = match mem::replace(&mut self.pulse, Pulse::Idle) {
            Pulse::High(segment, high) => (segment, high),
            // The process has to answer in order.
            other => {
                self.pulse = other;
                return;
            }
        };
        if let Some(selector) = &mut self.selector {
            let _ = selector.acknowledged_low(low.clone());
        }
        if low.failure.is_some() {
            let phase = AcknowledgementPhase::LowFailed;
            self.log_pulse(&segment, phase, &high, Some(&low));
        }
        let phase = AcknowledgementPhase::Completed;
        self.log_pulse(&segment, phase, &high, Some(&low));
    }

    /// The cameras are closed, and the answers that did not come never will.
    pub(super) fn end_pulse(&mut self) {
        let error = || SwitchError {
            error: CameraError::failed("the camera process ended before it answered"),
            timing: None,
        };
        if let Pulse::Raising(_) = self.pulse {
            self.raised(Err(error()));
        }
        if let Pulse::High(..) = self.pulse {
            self.lowered(Err(error()));
        }
    }

    /// A stop need not wait for the length of the pulse.
    pub(super) fn shorten_pulse(&mut self) {
        if !self.pulse.is_idle() {
            let order = CameraOrder::LowerAcknowledgement;
            self.effects.push_back(Effect::Cameras(order));
        }
    }

    fn switch(result: Result<Switched, SwitchError>) -> OutputSwitch {
        let (timing, failure) = match result {
            Ok(timing) => (timing, None),
            Err(SwitchError {
                error,
                timing: Some(timing),
            }) => (timing, Some(error.to_string())),
            Err(SwitchError {
                error,
                timing: None,
            }) => return failed_switch(error.to_string()),
        };
        OutputSwitch {
            started_ns: HostNanos(timing.started.0),
            completed_ns: HostNanos(timing.completed.0),
            failure,
        }
    }

    fn log_pulse(
        &mut self,
        segment: &SegmentRef,
        phase: AcknowledgementPhase,
        high: &OutputSwitch,
        low: Option<&OutputSwitch>,
    ) {
        let low_failure = low.and_then(|low| low.failure.clone());
        self.log(EventBody::Acknowledgement(Acknowledgement {
            segment: segment.clone(),
            repeated_failure: phase == AcknowledgementPhase::Completed && low_failure.is_some(),
            phase,
            failure: low_failure.or_else(|| high.failure.clone()),
            high_started_ns: high.started_ns,
            high_completed_ns: high.completed_ns,
            low_started_ns: low.map(|low| low.started_ns).filter(|time| time.0 != 0),
            low_completed_ns: low.map(|low| low.completed_ns).filter(|time| time.0 != 0),
        }));
    }
}
