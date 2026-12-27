//! The pulse on the acknowledgement output.

use std::{mem, time::Duration};

use cam_recorder_camera_protocol::{CameraError, Switched};
use cam_recorder_events::{
    Acknowledgement, AcknowledgementPhase, EventBody, HostNanos, SegmentRef,
};
use cam_recorder_segments::OutputSwitch;

use super::{CameraOrder, Closed, Core, Disposition, Effect};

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

    pub(super) fn raised(&mut self, result: Result<Switched, CameraError>) {
        let Pulse::Raising(segment) = &self.pulse else {
            return;
        };
        let segment = segment.clone();
        // Then nobody has tried, and no answer about the end of the pulse comes.
        let is_over = matches!(&result, Err(CameraError::NotPossibleNow(_)));
        let high = self.switch(result);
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

    pub(super) fn lowered(&mut self, result: Result<Switched, CameraError>) {
        let low = self.switch(result);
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
    pub(super) fn end_pulse(&mut self, closed: &Closed) {
        if let Pulse::Raising(_) = self.pulse {
            self.raised(Err(CameraError::failed(
                "the camera process ended before reporting high",
            )));
        }
        if let Pulse::High(..) = self.pulse {
            let reason = "the camera process ended before reporting low";
            // Cleanup can prove it is safe to restart, but cannot prove the pulse
            // of this recording. Keep the missing reply as a loss in the selector.
            if self.disposition == Disposition::Recovering
                && self.capture.is_lost()
                && closed.outputs_off()
            {
                self.lowered_with(failed_switch(reason.into()));
            } else {
                self.lowered(Err(CameraError::failed(reason)));
            }
        }
    }

    /// A stop need not wait for the length of the pulse.
    pub(super) fn shorten_pulse(&mut self) {
        if !self.pulse.is_idle() {
            let order = CameraOrder::LowerAcknowledgement;
            self.effects.push_back(Effect::Cameras(order));
        }
    }

    fn switch(&mut self, result: Result<Switched, CameraError>) -> OutputSwitch {
        if self.managed
            && let Err(error) = &result
        {
            self.fail(
                cam_recorder_events::ErrorType::Hardware,
                format!("Acknowledgement failed: {error}"),
            );
        }
        match result {
            Ok(Switched { started, completed }) => OutputSwitch {
                started_ns: HostNanos(started.0),
                completed_ns: HostNanos(completed.0),
                failure: None,
            },
            Err(error) => failed_switch(error.to_string()),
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
