//! Play requests on the host clock even while acquisition or writers are busy.

use cam_recorder_events::{EventBody, LifecycleState};
use cam_recorder_requests::{
    Input, MonotonicNanos, RecordingRequest, RequestSource, StopCause, StopRequest,
};
use std::{
    io,
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    thread,
    time::{Duration, Instant},
};

pub(crate) struct Schedule {
    pub description: String,
    // Startup waits do not consume the session's input queue. Give them
    // the same absolute deadline as the timer waiting for the first arm.
    pub arm_by: Instant,
    armed: Option<Sender<Instant>>,
    // Disconnect this channel to cancel a pending timer immediately.
    timer: Option<Sender<()>>,
    pending: usize,
    stop: Option<Sender<Input>>,
}

impl Schedule {
    pub const ARM_TIMEOUT: &str = "simulation did not arm before the deadline";

    pub fn new(
        description: String,
        offsets: Vec<Duration>,
        signals: Receiver<Input>,
        deadline: Instant,
    ) -> io::Result<(Self, Receiver<Input>)> {
        let arm_by = deadline.min(Instant::now() + Duration::from_secs(240));
        let pending = offsets.len();
        let (armed, start) = mpsc::channel::<Instant>();
        let (timer, cancelled) = mpsc::channel();
        let (send, inputs) = mpsc::channel();
        let stop = send.clone();
        let forward = send.clone();
        thread::Builder::new()
            .name("simulation-signals".into())
            .spawn(move || {
                for input in signals {
                    if forward.send(input).is_err() {
                        break;
                    }
                }
            })?;
        thread::Builder::new()
            .name("simulation-requests".into())
            .spawn(move || {
                // A deadline ends admission through the session's input queue.
                // The recorder still owns the writers until they drain.
                let remaining = || deadline.saturating_duration_since(Instant::now());
                let timeout = |reason: &'static str| {
                    let reason = if remaining().is_zero() {
                        super::TIMEOUT
                    } else {
                        reason
                    };
                    let _ = send.send(Input::Failed(io::Error::other(reason)));
                };
                let origin =
                    match start.recv_timeout(arm_by.saturating_duration_since(Instant::now())) {
                        Ok(origin) => origin,
                        Err(RecvTimeoutError::Disconnected) => return,
                        Err(RecvTimeoutError::Timeout) => {
                            timeout(Self::ARM_TIMEOUT);
                            return;
                        }
                    };
                if origin >= arm_by {
                    timeout(Self::ARM_TIMEOUT);
                    return;
                }
                for offset in offsets {
                    let delay = (origin + offset)
                        .min(deadline)
                        .saturating_duration_since(Instant::now());
                    if cancelled.recv_timeout(delay) != Err(RecvTimeoutError::Timeout) {
                        return;
                    }
                    if remaining().is_zero() {
                        timeout(super::TIMEOUT);
                        return;
                    }
                    if send
                        .send(Input::Request(RecordingRequest {
                            detected: MonotonicNanos::now(),
                            source: RequestSource::Keyboard,
                        }))
                        .is_err()
                    {
                        return;
                    }
                }
                if cancelled.recv_timeout(remaining().min(Duration::from_secs(180)))
                    == Err(RecvTimeoutError::Timeout)
                {
                    timeout("simulation did not finish within three minutes of the final request");
                }
            })?;
        Ok((
            Self {
                description,
                arm_by,
                armed: Some(armed),
                timer: Some(timer),
                pending,
                stop: Some(stop),
            },
            inputs,
        ))
    }

    pub fn observe(&mut self, event: &EventBody) {
        let outstanding = match event {
            EventBody::ShutdownRequested(_) => {
                self.armed = None;
                self.timer = None;
                self.stop = None;
                return;
            }
            EventBody::Lifecycle(state) if state.state == LifecycleState::Armed => {
                if let Some(start) = self.armed.take() {
                    let _ = start.send(Instant::now());
                }
                return;
            }
            EventBody::Request(request) => {
                self.pending = self.pending.saturating_sub(1);
                request.capacity.outstanding_segments
            }
            EventBody::CapacityReleased(release) => release.capacity.outstanding_segments,
            _ => return,
        };
        // Include refusals in the count. The last decision can be a refusal
        // while a previous recording is still capturing or being saved.
        if self.pending == 0
            && outstanding == 0
            && let Some(stop) = self.stop.take()
        {
            let _ = stop.send(Input::Stop(StopRequest {
                cause: StopCause::CtrlC,
                detected: MonotonicNanos::now(),
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cam_recorder_events::{
        Capacity, CapacityReleased, Decision, EventId, HostNanos, Lifecycle, RejectionReason,
        Request, RequestRoute, SegmentRef,
    };
    use std::num::NonZeroU64;

    #[test]
    fn a_deadline_goes_through_the_session_before_more_requests() {
        let (_signals, receiver) = mpsc::channel();
        let (_schedule, inputs) = Schedule::new(
            String::new(),
            vec![Duration::ZERO],
            receiver,
            Instant::now(),
        )
        .unwrap();
        let Input::Failed(error) = inputs.recv_timeout(Duration::from_secs(2)).unwrap() else {
            panic!("expected the deadline to stop the session");
        };
        assert_eq!(error.to_string(), super::super::TIMEOUT);
    }

    #[test]
    fn final_refusal_waits_for_the_previous_recording() {
        let (_signals, receiver) = mpsc::channel();
        let (mut schedule, inputs) = Schedule::new(
            String::new(),
            vec![Duration::ZERO; 2],
            receiver,
            Instant::now() + Duration::from_secs(60),
        )
        .unwrap();
        assert!(inputs.try_recv().is_err());
        schedule.observe(&EventBody::Lifecycle(Lifecycle {
            state: LifecycleState::Armed,
            request_gate: None,
        }));
        let segment = SegmentRef {
            event_id: EventId::new("one").unwrap(),
            capture_acquisition_index: NonZeroU64::MIN,
            configuration_revision: 0,
        };
        let decided = |decision| {
            EventBody::Request(Box::new(Request {
                source: cam_recorder_events::RequestSource::Keyboard,
                detected_ns: HostNanos(1),
                configured_input: "Ctrl+R".into(),
                decision_timestamp_ns: HostNanos(2),
                route: RequestRoute::AsAnnounced,
                capacity: Capacity {
                    recording_capacity: NonZeroU64::MIN,
                    outstanding_segments: 1,
                },
                decision,
            }))
        };
        for decision in [
            Decision::Accepted {
                segment: segment.clone(),
                boundary_committed_ns: HostNanos(2),
            },
            Decision::Rejected {
                reason: RejectionReason::WriterBusy,
                limit: None,
                error: None,
            },
        ] {
            assert!(matches!(
                inputs.recv_timeout(Duration::from_secs(2)),
                Ok(Input::Request(_))
            ));
            schedule.observe(&decided(decision));
        }
        assert!(inputs.try_recv().is_err());
        schedule.observe(&EventBody::CapacityReleased(CapacityReleased {
            segment,
            capacity: Capacity {
                recording_capacity: NonZeroU64::MIN,
                outstanding_segments: 0,
            },
        }));
        assert!(matches!(inputs.try_recv(), Ok(Input::Stop(_))));
    }
}
