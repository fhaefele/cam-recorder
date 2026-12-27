//! What a session can do in which state, and what its events have to say there.

use super::{
    recording::{Recording, recording_name, split},
    session::{Conflict, Facts, agree},
    trouble::Troubles,
};
use crate::{
    AcknowledgementOutput, AcquisitionStopped, CleanupStage, ConfigurationApplied, Decision,
    DrainReason, ErrorType, EventBody, EventId, FrameLoss, HostNanos, Lifecycle, LifecycleState,
    PerCamera, RecordingSummary, RequestGate, SegmentRef, SessionStart, ShutdownComplete, Startup,
    StopReason, Stopped,
};
use serde_json::{Map, Value};
use std::{
    collections::{HashMap, hash_map::Entry as Slot},
    num::NonZeroU64,
    path::Path,
    sync::Arc,
};

/// The state of a session after the lines so far. It is not larger than they are.
///
/// An event is allowed only in the states of this table and only with the facts
/// that it asks for. In any other state, or with other facts, it contradicts the
/// lines before it. "Running" is `Open` or `Armed`.
///
/// | Event | State before | What it has to say | State after |
/// |---|---|---|---|
/// | `session-start` | none | | `Opening` |
/// | `front-gpio-startup`, `camera-timing`, `integrity-counters` | before `Stopped` | | the cameras are in use |
/// | `startup` | `Opening`, not stopping, recovery none or `Restarting` | the same run, cameras and windows that agree with the settings | `Open` |
/// | `hardware-configuration` | `Open` | the cameras of the settings | |
/// | `acknowledgement-startup` | `Open` | validated | |
/// | `lifecycle` hardware-ready | `Open` | | |
/// | `lifecycle` arming, writer_busy, tuning-draining | running | | `Open` |
/// | `lifecycle` armed, capturing_post; `tuning-locked` | running | the gate is not closed | `Armed` |
/// | `request` accepted | `Armed`, not stopping, no recovery, no other capture | the running acquisition and settings, a new file in the directory of the others | |
/// | `request` rejected | after `Opening` | | |
/// | `configuration-applied` | `Open`, not stopping, no recovery, no capture | a later revision, the same cameras | |
/// | `integrity-fault`, `frame-loss` observed | any | the recording that is being captured, if there is one | recovery `Fault` |
/// | `lifecycle` frame-triggers-stopped | before `Closing` | the gate is not open | `Closing` |
/// | `acquisition-stopped` | before `Stopped` | the Frame Triggers stopped, no new fault | `Stopped` |
/// | `recovery-started` | recovery `Fault`, not `Opening` or `Stopped`, not stopping | | recovery `Started` |
/// | `recovery-acquisition-stopped` | recovery `Started`, `Stopped` | output low, Frame Triggers stopped | recovery `Closed` |
/// | `recovery-restarting` | recovery `Closed` | the next acquisition | recovery `Restarting`, `Opening` |
/// | `recovery-retry` | recovery `Restarting`, `Opening` | | |
/// | `recovery-history-ready` | recovery `Restarting`, running | the pre-trigger frames of the settings | recovery `Ready` |
/// | `recovery-complete` | recovery `Ready`, running | the same | no recovery |
/// | `recovery-cancelled` | any recovery | a reason of the operator | recovery `Cancelled`, stopping |
/// | `shutdown-requested` | any | | stopping, if the operator wants it |
/// | `shutdown-complete` | `Stopped`, or `Opening` with no camera in use; recovery none or `Cancelled` | output low and Frame Triggers stopped, or not opened if no event says that a camera was; no outstanding segments; the counts of the events | `Ended` |
///
/// The events of an accepted recording have their own table, see [`Recording`].
/// Every event also needs the running acquisition, the running settings and a
/// time after the start. A rejected request can have older settings, because
/// another thread reports it.
///
/// These say nothing that the result depends on, so they are allowed anywhere:
/// `resource-preflight`, `preview-ready` (with the run directory of the others),
/// `preview-failure`, `trigger-eligibility`, `boundary-unavailable`,
/// `publication-monitor`, all other events of tuning, and all that this version
/// does not know.
///
/// `failure`, `recovery-failed`, `cleanup-failure` except for the terminal and
/// everything that says that the hardware, a recording or the log could not be
/// finished are [`Troubles`]. They can come at any time and are no contradiction.
pub(super) struct Run {
    started_ns: HostNanos,
    configuration_path: String,
    pub run_directory: String,
    /// From the first `startup`.
    run_id: Option<String>,
    acquisition: NonZeroU64,
    revision: u64,
    phase: Phase,
    recovery: Recovery,
    /// The operator wants the session to end.
    is_stopping: bool,
    /// An event since the last stop speaks for open cameras.
    is_in_use: bool,
    /// The same for the whole session.
    was_in_use: bool,
    /// Of the last `startup` or change of settings.
    settings: Option<Settings>,
    rejected: u64,
    /// The directory of the recordings, exactly as the first one spells it.
    recordings_directory: Option<String>,
    pub accepted: HashMap<EventId, Recording>,
    /// About how much memory they need.
    pub held_bytes: usize,
    last_accepted: Option<EventId>,
    pub troubles: Troubles,
    /// From `shutdown-complete`, if it agrees with the lines before it.
    pub summary: Option<RecordingSummary>,
}

/// The progress of one acquisition.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Phase {
    Opening,
    /// No request can be accepted.
    Open,
    Armed,
    Closing,
    Stopped,
    Ended,
}

/// The way from a fault to an acquisition that works again.
#[derive(Clone, Copy, PartialEq)]
enum Recovery {
    None,
    Fault,
    Started,
    Closed,
    Restarting,
    Ready,
    Cancelled,
}

/// What a capture needs to be whole.
struct Settings {
    pre_trigger_frames: u64,
    /// The length of the window for every camera.
    frames: Arc<PerCamera<u64>>,
}

impl Settings {
    /// From a configuration in its canonical form.
    fn read(configuration: &Map<String, Value>) -> Option<Self> {
        let window = configuration.get("recording")?;
        let number = |key| window.get(key)?.as_u64();
        let pre_trigger_frames = number("pre_trigger_frames")?;
        let length = pre_trigger_frames.checked_add(number("post_trigger_frames")?)?;
        let cameras = configuration
            .values()
            .filter_map(|section| section.get("hardware_id")?.as_str());
        let frames: PerCamera<_> = cameras.map(|id| (id.to_owned(), length)).collect();
        (length > 0 && !frames.is_empty()).then_some(Self {
            pre_trigger_frames,
            frames: Arc::new(frames),
        })
    }

    fn has_cameras<'a>(&self, ids: impl ExactSizeIterator<Item = &'a String>) -> bool {
        let count = ids.len();
        count == self.frames.len() && ids.into_iter().all(|id| self.frames.contains_key(id))
    }
}

fn fits(place: bool) -> Result<(), Conflict> {
    agree(place, Conflict::Place)
}

impl Run {
    pub fn new(facts: Facts, start: &SessionStart) -> Self {
        Self {
            configuration_path: start.configuration_path.clone(),
            run_directory: start.run_directory.clone(),
            ..Self::without_start(facts)
        }
    }

    /// For events whose `session-start` is missing.
    pub fn without_start(facts: Facts) -> Self {
        Self {
            started_ns: facts.monotonic_ns,
            configuration_path: String::new(),
            run_directory: String::new(),
            run_id: None,
            acquisition: NonZeroU64::MIN,
            revision: 0,
            phase: Phase::Opening,
            recovery: Recovery::None,
            is_stopping: false,
            is_in_use: false,
            was_in_use: false,
            settings: None,
            rejected: 0,
            recordings_directory: None,
            accepted: HashMap::new(),
            held_bytes: 0,
            last_accepted: None,
            troubles: Troubles::default(),
            summary: None,
        }
    }

    /// Takes the facts of an intact line, or tells what they contradict.
    ///
    /// Every fact is noted before it is compared, and every step is taken. What
    /// the later lines say is then still known after a contradiction.
    pub fn observe(&mut self, facts: Facts) -> Result<(), Conflict> {
        let common = self.follow(facts);
        let own = facts.body.map_or(Ok(()), |body| self.take(facts, body));
        common.and(own)
    }

    /// The facts that every event has, also one of a later version.
    pub fn follow(&self, facts: Facts) -> Result<(), Conflict> {
        agree(
            facts.monotonic_ns >= self.started_ns,
            Conflict::OlderThanStart,
        )?;
        agree(
            facts.acquisition_index == self.acquisition,
            Conflict::Acquisition,
        )?;
        let is_current = match facts.body {
            None | Some(EventBody::ConfigurationApplied(_) | EventBody::Request(_)) => true,
            // It has the settings of its recording.
            Some(body) if body.segment().is_some() => true,
            Some(_) => facts.configuration_revision == self.revision,
        };
        agree(is_current, Conflict::Revision)
    }

    fn take(&mut self, facts: Facts, body: &EventBody) -> Result<(), Conflict> {
        match body {
            EventBody::Startup(startup) => self.open(startup),
            EventBody::FrontGpioStartup(_)
            | EventBody::CameraTiming(_)
            | EventBody::IntegrityCounters(_) => {
                self.use_cameras();
                fits(self.phase < Phase::Stopped)
            }
            EventBody::HardwareConfiguration(hardware) => {
                fits(self.phase == Phase::Open)?;
                let settings = self.settings.as_ref();
                let is_same = settings.is_some_and(|it| it.has_cameras(hardware.camera_ids.iter()));
                agree(is_same, Conflict::Settings)
            }
            EventBody::AcknowledgementStartup(route) => {
                fits(self.phase == Phase::Open && route.validated)
            }
            EventBody::PreviewReady(preview) => self.has_directory(&preview.run_directory),
            EventBody::Lifecycle(lifecycle) => self.pass(lifecycle),
            EventBody::TuningLocked(_) => self.arm(Phase::Armed),
            EventBody::ConfigurationApplied(applied) => {
                self.change_settings(facts.configuration_revision, applied)
            }
            EventBody::Request(request) => match &request.decision {
                Decision::Accepted { segment, .. } => self.accept(segment),
                Decision::Rejected { .. } => {
                    self.rejected += 1;
                    fits(self.phase > Phase::Opening)
                }
            },
            EventBody::IntegrityFault(fault) => {
                self.fail(&fault.fault.reason);
                match &fault.segment {
                    Some(segment) => self.observe_recording(segment, body),
                    None => {
                        // The recording that is being captured has to be named.
                        let silent = self.capture().filter(|recording| !recording.is_captured());
                        let is_silent = silent.map(Recording::doubt).is_some();
                        fits(!is_silent)
                    }
                }
            }
            EventBody::FrameLoss(FrameLoss::Observed(_)) => {
                self.fail("a frame was lost");
                Ok(())
            }
            EventBody::AcquisitionStopped(stopped) => self.stop_cameras(stopped),
            EventBody::RecoveryStarted(recovery) => {
                let is_due = self.recovery == Recovery::Fault
                    && (Phase::Open..=Phase::Closing).contains(&self.phase)
                    && !self.is_stopping;
                self.recover(is_due, Recovery::Started, &recovery.fault.reason)
            }
            EventBody::RecoveryAcquisitionStopped(stopped) => {
                let is_due = self.recovery == Recovery::Started && self.phase == Phase::Stopped;
                let is_safe = has_stopped(stopped);
                self.recover(is_due && is_safe, Recovery::Closed, ENDLESS)
            }
            EventBody::RecoveryRestarting(restart) => {
                let next = self.acquisition.checked_add(1);
                self.acquisition = restart.next_acquisition_index;
                self.phase = Phase::Opening;
                let is_due = self.recovery == Recovery::Closed;
                let recovered = self.recover(is_due, Recovery::Restarting, ENDLESS);
                agree(next == Some(self.acquisition), Conflict::Acquisition)?;
                recovered
            }
            EventBody::RecoveryRetry(retry) => {
                let is_due = self.recovery == Recovery::Restarting && self.phase == Phase::Opening;
                self.recover(is_due, Recovery::Restarting, &retry.episode.fault.reason)
            }
            EventBody::RecoveryHistoryReady(ready) => {
                let is_due = self.recovery == Recovery::Restarting
                    && self.has_history(ready.pre_trigger_frames);
                self.recover(is_due, Recovery::Ready, ENDLESS)
            }
            EventBody::RecoveryComplete(complete) => {
                fits(
                    self.recovery == Recovery::Ready
                        && self.has_history(complete.pre_trigger_frames),
                )?;
                self.recovery = Recovery::None;
                self.troubles.fault = None;
                Ok(())
            }
            EventBody::RecoveryCancelled(cancelled) => {
                if !is_from_operator(&cancelled.reason) {
                    self.troubles.stop_with(&cancelled.reason);
                    self.fail(&cancelled.episode.fault.reason);
                    return Ok(());
                }
                let is_due = !matches!(self.recovery, Recovery::None | Recovery::Cancelled);
                self.recovery = Recovery::Cancelled;
                self.troubles.fault = None;
                self.is_stopping = true;
                fits(is_due)
            }
            EventBody::RecoveryFailed(failure) => {
                self.troubles
                    .end_with(&ErrorType::Acquisition, &failure.message);
                Ok(())
            }
            EventBody::Failure(failure) => {
                self.troubles
                    .end_with(&failure.error_type, &failure.message);
                Ok(())
            }
            EventBody::CleanupFailure(failure) => {
                // A terminal that stays as it was is no harm to the recordings.
                if failure.stage != CleanupStage::TerminalRestore {
                    self.troubles.shut_down_with(format!(
                        "the session failed to clean up ({}): {}",
                        failure.stage, failure.message
                    ));
                }
                Ok(())
            }
            EventBody::ShutdownRequested(stop) => {
                self.is_stopping |= is_from_operator(&stop.reason);
                if stop.reason == StopReason::IntegrityFault {
                    self.fail("the reason to stop was a fault");
                }
                self.troubles.stop_with(&stop.reason);
                Ok(())
            }
            EventBody::ShutdownComplete(shutdown) => self.end(shutdown),
            EventBody::ResourcePreflight(_)
            | EventBody::PreviewFailure(_)
            | EventBody::TriggerEligibility(_)
            | EventBody::BoundaryUnavailable(_)
            | EventBody::PublicationMonitor(_)
            | EventBody::TuningUnlocked(_)
            | EventBody::TuningOverwrite(_)
            | EventBody::TuningReload(_)
            | EventBody::TuningRearmWaitingInput(_)
            | EventBody::TuningOperationFailed(_)
            | EventBody::TuningRoiContext(_)
            | EventBody::TuningRoiSuggestion(_) => Ok(()),
            EventBody::PublicationDrained(drained) => {
                if drained.reason == DrainReason::WriterFailure {
                    self.troubles.stop_with(&StopReason::WriterFailure);
                }
                self.observe_recording(&drained.segment, body)
            }
            _ => match body.segment() {
                Some(segment) => self.observe_recording(segment, body),
                None => fits(false),
            },
        }
    }

    fn is_running(&self) -> bool {
        matches!(self.phase, Phase::Open | Phase::Armed)
    }

    fn use_cameras(&mut self) {
        self.is_in_use = true;
        self.was_in_use = true;
    }

    fn open(&mut self, startup: &Startup) -> Result<(), Conflict> {
        let is_due = self.phase == Phase::Opening
            && !self.is_stopping
            && matches!(self.recovery, Recovery::None | Recovery::Restarting);
        self.phase = Phase::Open;
        self.use_cameras();
        self.settings = Settings::read(&startup.resolved_configuration).filter(|settings| {
            let length = startup
                .pre_trigger_frames
                .checked_add(startup.post_trigger_frames);
            settings.pre_trigger_frames == startup.pre_trigger_frames
                && settings
                    .frames
                    .values()
                    .all(|&frames| Some(frames) == length)
                && settings.frames.len() as u64 == startup.camera_count
        });
        self.has_directory(&startup.run_directory)?;
        self.contains(&startup.effective_configuration_path)?;
        agree(
            startup.configuration_path == self.configuration_path,
            Conflict::ConfigurationPath,
        )?;
        let run_id = self.run_id.get_or_insert_with(|| startup.run_id.clone());
        agree(*run_id == startup.run_id, Conflict::RunId)?;
        fits(is_due)?;
        agree(self.settings.is_some(), Conflict::Settings)
    }

    fn pass(&mut self, lifecycle: &Lifecycle) -> Result<(), Conflict> {
        let has_gate = |gate| lifecycle.request_gate == Some(gate);
        match lifecycle.state {
            LifecycleState::HardwareReady => fits(self.phase == Phase::Open),
            LifecycleState::Arming
            | LifecycleState::WriterBusy
            | LifecycleState::TuningDraining => self.arm(Phase::Open),
            LifecycleState::Armed | LifecycleState::CapturingPost => {
                self.arm(if has_gate(RequestGate::Closed) {
                    Phase::Open
                } else {
                    Phase::Armed
                })
            }
            LifecycleState::FrameTriggersStopped => {
                let is_due = self.phase < Phase::Closing && !has_gate(RequestGate::Open);
                self.use_cameras();
                self.phase = self.phase.max(Phase::Closing);
                fits(is_due)
            }
            LifecycleState::FrameTriggerStopFailed => {
                self.use_cameras();
                self.troubles.shut_down_with(RUNNING.into());
                Ok(())
            }
            LifecycleState::Other(_) => fits(false),
        }
    }

    fn arm(&mut self, phase: Phase) -> Result<(), Conflict> {
        fits(self.is_running())?;
        self.phase = phase;
        Ok(())
    }

    fn change_settings(
        &mut self,
        revision: u64,
        applied: &ConfigurationApplied,
    ) -> Result<(), Conflict> {
        let is_newer = revision > self.revision;
        self.revision = revision;
        let is_due = self.phase == Phase::Open
            && !self.is_stopping
            && self.recovery == Recovery::None
            && self
                .capture()
                .is_none_or(|recording| recording.is_captured());
        let before = self.settings.take();
        let settings = Settings::read(&applied.resolved_configuration);
        self.settings = settings.filter(|settings| {
            before.is_some_and(|before| settings.has_cameras(before.frames.keys()))
        });
        self.contains(&applied.snapshot)?;
        agree(is_newer, Conflict::Revision)?;
        fits(is_due)?;
        agree(self.settings.is_some(), Conflict::Settings)
    }

    /// Whether running cameras can have delivered all frames before a trigger.
    fn has_history(&self, frames: u64) -> bool {
        let settings = self.settings.as_ref();
        self.is_running() && settings.is_some_and(|it| it.pre_trigger_frames == frames)
    }

    /// Notes a fault. It starts a new recovery, unless one is on its way that
    /// first has to stop the cameras or the operator did not wait for it.
    fn fail(&mut self, reason: &str) {
        match self.recovery {
            Recovery::Cancelled => return,
            Recovery::None | Recovery::Restarting | Recovery::Ready => {
                self.recovery = Recovery::Fault;
            }
            Recovery::Fault | Recovery::Started | Recovery::Closed => {}
        }
        self.troubles.fail_with(reason);
    }

    fn recover(&mut self, is_due: bool, next: Recovery, reason: &str) -> Result<(), Conflict> {
        self.recovery = next;
        self.troubles.fail_with(reason);
        fits(is_due)
    }

    fn stop_cameras(&mut self, stopped: &AcquisitionStopped) -> Result<(), Conflict> {
        let is_due = self.phase < Phase::Stopped;
        self.use_cameras();
        self.phase = Phase::Stopped;
        self.is_in_use = false;
        // Repeats the faults, or tells one that has no event of its own.
        if let Some(fault) = stopped.integrity_faults.first() {
            self.fail(&fault.reason);
        } else if stopped.observation_losses > 0 {
            self.fail("frames were lost");
        }
        match stopped.frame_triggers_stopped {
            Some(true) => {}
            Some(false) => self.troubles.shut_down_with(RUNNING.into()),
            None => self.troubles.shut_down_with(UNKNOWN.into()),
        }
        fits(is_due)
    }

    fn end(&mut self, shutdown: &ShutdownComplete) -> Result<(), Conflict> {
        if let Some(reason) = not_shut_down(&shutdown.stopped, self.was_in_use) {
            self.troubles.shut_down_with(reason);
        }
        let has_ended =
            self.phase == Phase::Stopped || self.phase == Phase::Opening && !self.is_in_use;
        self.phase = Phase::Ended;
        // A session that reports trouble can have ended anywhere.
        fits(has_ended || self.troubles.first().is_some())?;
        self.confirm(&shutdown.summary)?;
        self.summary = Some(shutdown.summary);
        Ok(())
    }

    fn has_directory(&self, run_directory: &str) -> Result<(), Conflict> {
        agree(run_directory == self.run_directory, Conflict::RunDirectory)
    }

    /// Whether a file is in the run directory. Only the last part of the
    /// directory is compared, because the path before it can lead through
    /// symbolic links that are resolved in one event and not in the other.
    fn contains(&self, file: &str) -> Result<(), Conflict> {
        let directory = Path::new(file).parent().and_then(Path::file_name);
        let run_directory = Path::new(&self.run_directory).file_name();
        // Without a start it is unknown, which says nothing about the file.
        let is_same = run_directory.is_none() || directory == run_directory;
        agree(is_same, Conflict::RunDirectory)
    }

    /// The recording that was accepted last.
    fn capture(&mut self) -> Option<&mut Recording> {
        self.accepted.get_mut(self.last_accepted.as_ref()?)
    }

    fn accept(&mut self, segment: &SegmentRef) -> Result<(), Conflict> {
        let mut possible = self.can_accept(segment);
        let number = self.accepted.len();
        let recording = match self.accepted.entry(segment.event_id.clone()) {
            Slot::Occupied(slot) => {
                // Not more than one of the two can be in the file.
                possible = possible.and(Err(Conflict::RepeatedAcceptance));
                slot.into_mut()
            }
            Slot::Vacant(slot) => {
                let settings = self.settings.as_ref();
                let expected = settings.map(|settings| settings.frames.clone());
                self.held_bytes += held_bytes(segment);
                slot.insert(Recording::new(number, segment, expected))
            }
        };
        if possible.is_err() {
            recording.doubt();
        }
        self.last_accepted = Some(segment.event_id.clone());
        possible
    }

    fn can_accept(&mut self, segment: &SegmentRef) -> Result<(), Conflict> {
        self.contains(segment.event_id.as_str())?;
        // The same directory in the same words and a name of its own mean a file
        // of its own. An incomplete recording has a name that no other can have.
        let (directory, _) = split(segment.event_id.as_str());
        let first = self
            .recordings_directory
            .get_or_insert_with(|| directory.to_owned());
        agree(first == directory, Conflict::RunDirectory)?;
        let has_name = recording_name(&segment.event_id).is_some();
        agree(has_name, Conflict::RecordingPath)?;
        agree(
            segment.capture_acquisition_index == self.acquisition,
            Conflict::Acquisition,
        )?;
        agree(
            segment.configuration_revision == self.revision,
            Conflict::Revision,
        )?;
        let is_free = self.accepted.contains_key(&segment.event_id)
            || self
                .capture()
                .is_none_or(|recording| recording.is_captured());
        fits(
            self.phase == Phase::Armed
                && self.recovery == Recovery::None
                && !self.is_stopping
                && is_free,
        )
    }

    /// An event about a recording that was not accepted proves that its request
    /// is missing. If it has another acquisition or other settings than the
    /// request, something else claims the same file.
    fn observe_recording(
        &mut self,
        segment: &SegmentRef,
        body: &EventBody,
    ) -> Result<(), Conflict> {
        let is_running = self.is_running() && segment.capture_acquisition_index == self.acquisition;
        let number = self.accepted.len();
        let (recording, known) = match self.accepted.entry(segment.event_id.clone()) {
            Slot::Occupied(slot) => {
                let recording = slot.into_mut();
                let is_same = recording.segment == *segment;
                (recording, agree(is_same, Conflict::Acceptance))
            }
            Slot::Vacant(slot) => {
                self.held_bytes += held_bytes(segment);
                (
                    slot.insert(Recording::new(number, segment, None)),
                    Err(Conflict::NeverAccepted),
                )
            }
        };
        if known.is_err() {
            recording.doubt();
        }
        known.and(recording.observe(body, is_running))
    }

    fn confirm(&self, summary: &RecordingSummary) -> Result<(), Conflict> {
        let events = self.counts();
        for (what, summary, events) in [
            ("valid recording", summary.saved_valid, events.saved_valid),
            (
                "invalid recording",
                summary.saved_invalid,
                events.saved_invalid,
            ),
            (
                "incomplete recording",
                summary.incomplete,
                events.incomplete,
            ),
            (
                "publication failure",
                summary.publication_failures,
                events.publication_failures,
            ),
            ("rejected request", summary.rejected, events.rejected),
        ] {
            agree(
                summary == events,
                Conflict::Count {
                    what,
                    summary,
                    events,
                },
            )?;
        }
        Ok(())
    }

    pub fn counts(&self) -> RecordingSummary {
        use super::RecordingResult::{Failed, Incomplete, Invalid, Valid};
        let mut counts = RecordingSummary {
            rejected: self.rejected,
            ..RecordingSummary::default()
        };
        for recording in self.accepted.values() {
            *match recording.result {
                Some(Valid) => &mut counts.saved_valid,
                Some(Invalid) => &mut counts.saved_invalid,
                Some(Incomplete) => &mut counts.incomplete,
                Some(Failed) | None => &mut counts.publication_failures,
            } += 1;
        }
        counts
    }
}

/// The path is also a key.
fn held_bytes(segment: &SegmentRef) -> usize {
    size_of::<(EventId, Recording)>() + 2 * segment.event_id.as_str().len()
}

const ENDLESS: &str = "its recovery has no end";
const RUNNING: &str = "the session ended without stopping the Frame Triggers";
const UNKNOWN: &str = "the session does not know whether the Frame Triggers stopped";

/// Not if this version does not know the reason.
fn is_from_operator(reason: &StopReason) -> bool {
    matches!(
        reason,
        StopReason::CtrlC | StopReason::Sigterm | StopReason::Sighup | StopReason::TerminalClosed
    )
}

fn has_stopped(stopped: &Stopped) -> bool {
    stopped.acknowledgement_output == AcknowledgementOutput::Low
        && stopped.frame_triggers_stopped == Some(true)
}

/// Only a session that never opened its cameras may leave their state unknown.
fn not_shut_down(stopped: &Stopped, was_in_use: bool) -> Option<String> {
    let output = &stopped.acknowledgement_output;
    let is_unused =
        *output == AcknowledgementOutput::NotOpened && stopped.frame_triggers_stopped.is_none();
    if stopped.outstanding_segments > 0 {
        let count = stopped.outstanding_segments;
        return Some(format!(
            "the session ended with {count} outstanding segments"
        ));
    }
    if !was_in_use {
        let reason = "the session stopped cameras that it never opened";
        return (!is_unused).then(|| reason.into());
    }
    match stopped.frame_triggers_stopped {
        Some(true) if has_stopped(stopped) => None,
        Some(true) => Some(format!(
            "the session left the acknowledgement output in the state {output}"
        )),
        Some(false) => Some(RUNNING.into()),
        None => Some(UNKNOWN.into()),
    }
}
