//! Which events of a log are known to be harmless.
//!
//! Everything else speaks against the session: a value that is not in these
//! lists, a word of a later version and a kind of event that is added here
//! without a decision, for which this module does not even compile.

use crate::{counters, problems::plural, timing::Irregularity};
use cam_recorder_events::{
    Acknowledgement, AcknowledgementOutput, AcknowledgementPhase, AcknowledgementRoute,
    AcquisitionStopped, CameraTimings, CounterErrors, Decision, DrainReason, EventBody, FrameLoss,
    Handoff, IntegrityCounters, Lifecycle, LifecycleState, PublicationContinuity, RejectionLimit,
    RejectionReason, Request, RequestGate, RequestRoute, RequestSource, StopReason, Stopped,
};

/// Cameras that count nothing say so in these words. It is no failed reading.
const NO_COUNTERS: &str = "camera group does not expose transport counters";
const NO_READY_COUNTS: &str = "camera group does not expose SDK-ready frame counts";

/// What an event says about the session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Meaning {
    Harmless,
    /// Known to be harmless for the recordings, but worth telling.
    Shown(String),
    /// Something went wrong, or this version cannot tell that nothing did.
    Trouble(String),
}

impl Meaning {
    /// `cameras_started` tells whether an acquisition has started before.
    ///
    /// The faults in an event are not judged here, because none is harmless.
    pub(crate) fn of(body: &EventBody, cameras_started: bool) -> Self {
        match body {
            // They tell what the session is going to do or was set to.
            EventBody::SessionStart(_)
            | EventBody::Startup(_)
            | EventBody::ResourcePreflight(_)
            | EventBody::HardwareConfiguration(_)
            | EventBody::PreviewReady(_)
            | EventBody::TriggerEligibility(_)
            | EventBody::PublicationMonitor(_)
            | EventBody::ConfigurationApplied(_)
            | EventBody::TuningLocked(_)
            | EventBody::TuningUnlocked(_)
            | EventBody::TuningOverwrite(_)
            | EventBody::TuningReload(_)
            | EventBody::TuningRearmWaitingInput(_)
            | EventBody::TuningRoiContext(_)
            | EventBody::TuningRoiSuggestion(_) => Self::Harmless,
            // The state of the request comes from them.
            EventBody::CaptureComplete(_)
            | EventBody::FrameLoss(FrameLoss::SegmentSummary(_))
            | EventBody::WriterStart(_)
            | EventBody::WriterComplete(_)
            | EventBody::SegmentIncompleteQueued(_)
            | EventBody::CapacityReleased(_) => Self::Harmless,
            // It is described as a fault.
            EventBody::IntegrityFault(_) => Self::Harmless,

            // The preview only gets copies of the images.
            EventBody::PreviewFailure(event) => Self::Shown(event.message.clone()),
            // Settings only count once they are applied, which is an event.
            EventBody::TuningOperationFailed(event) => {
                Self::Shown(format!("{}: {}", event.action, event.message))
            }

            EventBody::FrontGpioStartup(gpio) => objections([(
                gpio.front_gpi1_high,
                "the reference input of the front GPIO was low".into(),
            )]),
            EventBody::AcknowledgementStartup(route) => objections([(
                is_sound(route),
                "the acknowledgement route is not sound".into(),
            )]),
            EventBody::Lifecycle(event) => lifecycle(event),
            EventBody::Request(event) => request(event),
            EventBody::Acknowledgement(event) => acknowledgement(event),
            EventBody::PublicationContinuity(event) => {
                let state = &event.recorder_state;
                let after = event.transport_counters_after.is_some()
                    || event.handoff.transport_counter_errors.after.is_some();
                objections(
                    [
                        (is_usual(state), format!("the recorder went on as {state}")),
                        (after, "the transport counters after it are missing".into()),
                    ]
                    .into_iter()
                    .chain(handoff(&event.handoff))
                    .chain(changed_counters(event)),
                )
            }
            EventBody::PublicationDrained(event) => {
                // The other reasons are a fault and a failed recording. The
                // events that tell of them can be missing.
                let is_harmless =
                    matches!(event.reason, DrainReason::Tuning | DrainReason::Shutdown);
                objections(
                    [
                        (is_harmless, format!("the reason is {}", event.reason)),
                        (
                            !event.rearm_expected,
                            "the recorder was to be armed again, but was not".into(),
                        ),
                    ]
                    .into_iter()
                    .chain(handoff(&event.handoff)),
                )
            }
            EventBody::CameraTiming(event) => objections(timing(&event.cameras)),
            EventBody::SegmentIncomplete(event) => objections(timing(&event.camera_timing)),
            EventBody::IntegrityCounters(event) => objections(counters(event)),
            EventBody::AcquisitionStopped(event) => acquisition_stopped(event),
            EventBody::ShutdownRequested(event) => {
                // These are the ways to end a session on purpose.
                let is_wanted = matches!(
                    event.reason,
                    StopReason::CtrlC
                        | StopReason::Sigterm
                        | StopReason::Sighup
                        | StopReason::TerminalClosed
                );
                objections([(is_wanted, format!("the reason is {}", event.reason))])
            }
            EventBody::ShutdownComplete(event) => {
                let never_started = event.stopped.acknowledgement_output
                    == AcknowledgementOutput::NotOpened
                    && event.stopped.frame_triggers_stopped != Some(false)
                    && event.stopped.outstanding_segments == 0
                    && !cameras_started;
                if never_started {
                    Self::Harmless
                } else {
                    objections(stopped(&event.stopped))
                }
            }

            EventBody::FrameLoss(FrameLoss::Observed(loss)) => {
                let reason = loss.error_description.as_deref();
                let reason = reason.unwrap_or("no reason given");
                Self::Trouble(format!("a frame arrived as {}: {reason}", loss.status))
            }
            EventBody::BoundaryUnavailable(event) => {
                Self::Trouble(format!("{}: {}", event.stage, event.message))
            }
            EventBody::WriterFailure(event) => Self::Trouble(event.error.clone()),
            EventBody::Failure(event) => {
                Self::Trouble(format!("{}: {}", event.error_type, event.message))
            }
            EventBody::CleanupFailure(event) => {
                Self::Trouble(format!("{}: {}", event.stage, event.message))
            }
            EventBody::RecoveryStarted(event) => Self::Trouble(format!(
                "the cameras have to be started again: {}",
                event.fault.reason
            )),
            EventBody::RecoveryAcquisitionStopped(event) => {
                // Recordings can still be written then.
                let [output, triggers, _] = stopped(event);
                match objections([output, triggers]) {
                    Self::Harmless => {
                        Self::Trouble("the cameras were stopped to start them again".into())
                    }
                    problem => problem,
                }
            }
            EventBody::RecoveryRestarting(event) => Self::Trouble(format!(
                "acquisition {} is started",
                event.next_acquisition_index
            )),
            EventBody::RecoveryRetry(event) => {
                Self::Trouble(format!("the cameras did not open: {}", event.reason))
            }
            EventBody::RecoveryHistoryReady(_) => {
                Self::Trouble("the time before a request is covered by frames again".into())
            }
            EventBody::RecoveryComplete(event) => Self::Trouble(format!(
                "the cameras run again after {}",
                plural(event.episode.episode_attempts, "attempt", "attempts")
            )),
            EventBody::RecoveryCancelled(event) => {
                Self::Trouble(format!("the session was ended: {}", event.reason))
            }
            EventBody::RecoveryFailed(event) => Self::Trouble(event.message.clone()),
        }
    }
}

/// Names everything that is not known to be harmless.
fn objections(facts: impl IntoIterator<Item = (bool, String)>) -> Meaning {
    let wrong = facts.into_iter().filter(|(is_harmless, _)| !is_harmless);
    let wrong: Vec<_> = wrong.map(|(_, problem)| problem).collect();
    if wrong.is_empty() {
        Meaning::Harmless
    } else {
        Meaning::Trouble(wrong.join(", "))
    }
}

fn is_sound(route: &AcknowledgementRoute) -> bool {
    route.validated && route.details.gpio.front_gpi1_high
}

fn is_usual(state: &LifecycleState) -> bool {
    matches!(
        state,
        LifecycleState::HardwareReady
            | LifecycleState::Arming
            | LifecycleState::Armed
            | LifecycleState::CapturingPost
            | LifecycleState::WriterBusy
            | LifecycleState::TuningDraining
            | LifecycleState::FrameTriggersStopped
    )
}

fn lifecycle(event: &Lifecycle) -> Meaning {
    let gate = &event.request_gate;
    let has_known_gate = matches!(gate, None | Some(RequestGate::Open | RequestGate::Closed));
    objections([
        (
            is_usual(&event.state),
            format!("the state is {}", event.state),
        ),
        (has_known_gate, format!("the request gate is {gate:?}")),
    ])
}

fn request(event: &Request) -> Meaning {
    let is_known = matches!(
        event.source,
        RequestSource::Keyboard | RequestSource::FrontGpi0
    );
    let has_sound_route = match &event.route {
        RequestRoute::AsAnnounced => true,
        RequestRoute::Changed(Some(route)) => is_sound(route),
        // It is not there before the cameras have started.
        RequestRoute::Changed(None) => matches!(event.decision, Decision::Rejected { .. }),
    };
    let decision = match &event.decision {
        Decision::Accepted { .. } => (true, String::new()),
        Decision::Rejected {
            reason,
            limit,
            error,
        } => {
            // A request at the wrong moment is part of a sound session.
            let is_usual = matches!(
                reason,
                RejectionReason::NotArmed
                    | RejectionReason::CapturingPost
                    | RejectionReason::WriterBusy
                    | RejectionReason::BoundaryProcessing
                    | RejectionReason::AcknowledgementOutputBusy
                    | RejectionReason::ShuttingDown
                    | RejectionReason::Tuning
            ) && error.is_none();
            let has_known_limit = matches!(
                limit,
                None | Some(
                    RejectionLimit::Rows
                        | RejectionLimit::ConfiguredInput
                        | RejectionLimit::AcknowledgementRoute
                )
            );
            let error = error.as_ref().map(|error| format!(": {error}"));
            let error = error.unwrap_or_default();
            (
                is_usual && has_known_limit,
                format!("a request was rejected, {reason}{error}"),
            )
        }
    };
    objections([
        (is_known, format!("a request came from {}", event.source)),
        (
            has_sound_route,
            "the acknowledgement route is not sound".into(),
        ),
        decision,
    ])
}

fn acknowledgement(event: &Acknowledgement) -> Meaning {
    let is_known = matches!(
        event.phase,
        AcknowledgementPhase::CommandIssued | AcknowledgementPhase::Completed
    );
    let phase = &event.phase;
    let failure = event.failure.as_deref().unwrap_or("no reason given");
    objections([
        (is_known, format!("the output is {phase}")),
        (
            event.failure.is_none() && !event.repeated_failure,
            failure.into(),
        ),
        (
            event.phase != AcknowledgementPhase::Completed || event.low_completed_ns.is_some(),
            "nothing tells when the output was switched off".into(),
        ),
    ])
}

fn is_known_error(error: Option<&str>, no_interface: &str) -> bool {
    error.is_none_or(|error| error == no_interface)
}

fn handoff(handoff: &Handoff) -> impl Iterator<Item = (bool, String)> + use<> {
    let CounterErrors { before, after } = &handoff.transport_counter_errors;
    let has_counters = handoff.transport_counters_before.is_some() || before.is_some();
    let errors = [before, after].map(|error| {
        let error = error.as_deref();
        (
            is_known_error(error, NO_COUNTERS),
            format!(
                "the transport counters cannot be read: {}",
                error.unwrap_or_default()
            ),
        )
    });
    let missing = (
        has_counters,
        "the transport counters before it are missing".into(),
    );
    errors.into_iter().chain([missing])
}

/// Without a fault they stay the same.
fn changed_counters(event: &PublicationContinuity) -> impl Iterator<Item = (bool, String)> {
    let shown = |value: Option<u64>| value.map_or("unknown".into(), |value| value.to_string());
    counters::changes(event).into_iter().map(move |change| {
        let text = format!(
            "{} of camera {} was {} before and {} after it",
            change.counter,
            change.camera,
            shown(change.before),
            shown(change.after)
        );
        (false, text)
    })
}

fn timing(cameras: &CameraTimings) -> impl Iterator<Item = (bool, String)> {
    let irregular = |(camera, timing): (&String, _)| {
        let found = Irregularity::of(timing)?;
        Some((false, found.describe(&found, camera)))
    };
    cameras.iter().filter_map(irregular)
}

fn counters(event: &IntegrityCounters) -> Vec<(bool, String)> {
    let error = event.error.as_deref();
    if error == Some(NO_COUNTERS) {
        return Vec::new();
    }
    let mut facts = vec![(
        error.is_none(),
        format!(
            "the transport counters cannot be read: {}",
            error.unwrap_or_default()
        ),
    )];
    // A camera that follows another one has no counters of the generator. The
    // recorder gives a reason for each of them.
    facts.extend(event.unavailable.iter().map(|(camera, missing)| {
        let reasons = event.unavailable_reasons.get(camera);
        let is_explained = |counter: &String| reasons.is_some_and(|all| all.contains_key(counter));
        let unexplained: Vec<_> = missing.iter().filter(|one| !is_explained(one)).collect();
        (
            unexplained.is_empty(),
            format!("camera {camera} does not tell {unexplained:?}"),
        )
    }));
    facts
}

fn acquisition_stopped(event: &AcquisitionStopped) -> Meaning {
    match (stopped_acquisition(event), &event.preview_failure_message) {
        // The preview only gets copies of the images.
        (Meaning::Harmless, Some(message)) => {
            Meaning::Shown(format!("the preview failed: {message}"))
        }
        (meaning, _) => meaning,
    }
}

fn stopped_acquisition(event: &AcquisitionStopped) -> Meaning {
    let counts = &event.observed_counts;
    let mut different = counts
        .values()
        .skip_while(|&count| Some(count) == counts.values().next());
    let transport = event.transport_counter_error.as_deref();
    let ready = event.ready_frame_count_error.as_deref();
    let has_transport = event.transport_counters.is_some() || transport.is_some();
    let has_ready = event.ready_frame_counts.is_some() || ready.is_some();
    objections(
        [
            (
                event.frame_triggers_stopped == Some(true),
                "the Frame Triggers did not stop for certain".into(),
            ),
            (
                !event.trigger_eligible,
                "requests were still accepted".into(),
            ),
            (
                event.observation_losses == 0,
                format!(
                    "{} lost",
                    plural(event.observation_losses, "frame was", "frames were")
                ),
            ),
            (
                different.next().is_none(),
                format!("the cameras delivered different numbers of frames: {counts:?}"),
            ),
            (
                has_transport && is_known_error(transport, NO_COUNTERS),
                format!(
                    "the transport counters cannot be read: {}",
                    transport.unwrap_or("they are missing")
                ),
            ),
            (
                has_ready && is_known_error(ready, NO_READY_COUNTS),
                format!(
                    "the frames that were ready cannot be counted: {}",
                    ready.unwrap_or("the counts are missing")
                ),
            ),
        ]
        .into_iter()
        .chain(timing(&event.camera_timing)),
    )
}

fn stopped(event: &Stopped) -> [(bool, String); 3] {
    [
        (
            event.acknowledgement_output == AcknowledgementOutput::Low,
            format!(
                "the acknowledgement output is {}",
                event.acknowledgement_output
            ),
        ),
        (
            event.frame_triggers_stopped == Some(true),
            "the Frame Triggers did not stop for certain".into(),
        ),
        (
            event.outstanding_segments == 0,
            plural(
                event.outstanding_segments,
                "recording is unfinished",
                "recordings are unfinished",
            ),
        ),
    ]
}
