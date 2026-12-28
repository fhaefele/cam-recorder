//! What a session can do in which state, and what its events have to say there.

mod tuning;

use super::{
    recording::{Recording, recording_name, split},
    session::{Conflict, Facts, agree},
    trouble::Troubles,
};
use crate::{
    AcknowledgementOutput, AcquisitionStopped, CleanupStage, ConfigurationApplied, Decision,
    DrainReason, EventBody, EventId, FrameLoss, HostNanos, Lifecycle, LifecycleState, PerCamera,
    RecordingSummary, SegmentRef, SessionStart, ShutdownComplete, Startup, StopReason, Stopped,
};
use cam_recorder_model::SegmentWindow;
use serde_json::{Map, Value};
use std::{
    collections::{BTreeSet, HashMap, hash_map::Entry as Slot},
    num::NonZeroU64,
    path::Path,
    sync::Arc,
};
use tuning::Tuning;

/// The state of a session after the lines so far. It is not larger than they are.
///
/// Several threads report what happens, so the order of two events counts only
/// where one of them is the cause of the other. An event of this table that comes
/// in another state, or says something else, contradicts the lines before it.
///
/// | Event | Needs | What it has to say | After it |
/// |---|---|---|---|
/// | `session-start` | the first line | | |
/// | `front-gpio-startup` | cameras not `Stopped` | | cameras `FrontGpio`, if they were `Unopened` |
/// | `acknowledgement-startup`, `camera-timing`, `integrity-counters` | cameras not `Stopped` | the route validated | cameras `Opening` unless already `Running` |
/// | `hardware-configuration` | cameras not `Stopped` | exactly the cameras of the settings, also if those come later | the same |
/// | `startup` | cameras `Unopened`, `FrontGpio` or `Opening` | the same run and the same settings as before; cameras and windows that agree with them | cameras `Running` |
/// | `tuning-unlocked` with explicit restarts | cameras `Running`, all recordings drained | | no acceptance until `tuning-locked` |
/// | `tuning-restarting` | unlocked, cameras `Stopped`, no fault | low output, stopped triggers, no recordings outstanding | next acquisition, cameras `Unopened` |
/// | `tuning-roi-context` with explicit restarts | tuning restart, cameras `FrontGpio` | the same camera positions and recording settings, a temporary rate and the selected region at the origin | cameras `Running`, restore before Apply or Lock |
/// | `configuration-applied` | before the new acquisition opens, or for legacy logs while running outside recovery | a later revision, the same cameras | |
/// | `request` accepted | cameras `Running` | the running acquisition and settings, a new file in the directory of the others | |
/// | `integrity-fault`, `frame-loss` observed, `shutdown-requested` for a fault | cameras not `Stopped` | | recovery `Fault`, cameras `Opening` unless already `Running` |
/// | `acquisition-stopped` | | the Frame Triggers stopped, no new fault | cameras `Stopped` |
/// | `recovery-started` | recovery `Fault` | | recovery `Started` |
/// | `recovery-acquisition-stopped` | recovery `Started`, cameras `Stopped` | output low, Frame Triggers stopped | recovery `Closed` |
/// | `recovery-restarting` | recovery `Closed` | the next acquisition | recovery `Restarting`, cameras `Unopened` |
/// | `recovery-retry` | a recovery that has started and not ended | | cameras `Unopened`, if they were `FrontGpio` |
/// | `recovery-history-ready` | recovery `Restarting` or `Fault`, cameras `Running` | the pre-trigger frames of the settings | recovery `Ready`, but a new fault stays |
/// | `recovery-complete` | recovery `Ready` or `Fault`, cameras `Running` | the same | no recovery, but a new fault stays |
/// | `recovery-cancelled` | a recovery that has started | a reason of the operator | recovery `Cancelled`, which no fault changes |
/// | `recovery-cancelled` | recovery `Fault` | a reason of the operator | the fault stays |
/// | `recovery-cancelled` | | another reason | the session has failed, whatever follows |
/// | `shutdown-complete` | cameras `Unopened` or `Stopped`, an `acquisition-stopped` if a notice says that a camera was used in this acquisition, recovery none or `Cancelled` | output low and Frame Triggers stopped, or not opened if no event says that a camera was; no outstanding segments; the counts of the events | the last line |
///
/// The events of an accepted recording have their own table, see [`Recording`].
/// A fault makes every recording of its acquisition doubtful that is accepted
/// after it or whose `capture-complete` is still missing, also if it names
/// another one. Hardware or a `startup` that contradicts the settings leaves no
/// recording of its acquisition proven, whenever it comes.
///
/// Every event also needs the running acquisition, the running settings and a
/// time after the start. A rejected request can have settings that were replaced,
/// because another thread reports it, but not others.
///
/// `resource-preflight`, `preview-ready` (with the run directory of the others),
/// `preview-failure`, `notice`, `trigger-eligibility`, `boundary-unavailable`,
/// `publication-monitor`, `shutdown-requested` for another reason, `lifecycle`,
/// all other events of tuning and everything that this version does not know
/// are allowed even after `acquisition-stopped`. The most that they prove is
/// that cameras were used in the acquisition of the event.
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
    /// That one and all before it.
    revisions: BTreeSet<u64>,
    cameras: Cameras,
    /// An event of the session speaks for open cameras.
    has_used_cameras: bool,
    recovery: Recovery,
    tuning: Tuning,
    /// The operator can cancel a recovery only after it has started.
    is_recovering: bool,
    /// The cameras started again, and the recovery is not complete yet.
    is_restarting: bool,
    /// The running acquisition has lost a frame or the like.
    is_faulty: bool,
    /// The acquisitions whose hardware or `startup` contradicts the settings.
    disputed: BTreeSet<NonZeroU64>,
    /// Of the last `startup` or change of settings.
    settings: Option<Settings>,
    /// The cameras that the hardware has before the first `startup`, sorted.
    hardware: Option<Vec<String>>,
    rejected: u64,
    /// The directory of the recordings, exactly as the first one spells it.
    recordings_directory: Option<String>,
    pub accepted: HashMap<EventId, Recording>,
    held_text_bytes: usize,
    pub troubles: Troubles,
    /// From `shutdown-complete`, if it agrees with the lines before it.
    pub summary: Option<RecordingSummary>,
}

/// The cameras of one acquisition.
#[derive(Clone, Copy, PartialEq)]
enum Cameras {
    Unopened,
    /// An attempt can set up the front connector and then find no cameras.
    FrontGpio,
    /// Camera use is proven, even if the startup event has not arrived.
    Opening,
    Running,
    Stopped,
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
#[derive(PartialEq)]
struct Settings {
    pre_trigger_frames: u64,
    /// The length of the window for every camera.
    frames: Arc<PerCamera<u64>>,
}

impl Settings {
    /// From a configuration in its canonical form. Nothing if no recording can have
    /// these settings.
    fn read(configuration: &Map<String, Value>) -> Option<Self> {
        let window = configuration.get("recording")?;
        let number = |key| u32::try_from(window.get(key)?.as_u64()?).ok();
        let [before, after] = ["pre_trigger_frames", "post_trigger_frames"].map(number);
        let window = SegmentWindow::new(before?, after?).ok()?;
        let cameras: Vec<_> = configuration
            .values()
            .filter_map(|section| section.get("hardware_id")?.as_str())
            .collect();
        let length = window.total_frames().into();
        let frames: PerCamera<_> = cameras.iter().map(|&id| (id.into(), length)).collect();
        // Two sections for one camera contradict each other.
        (!frames.is_empty() && frames.len() == cameras.len()).then_some(Self {
            pre_trigger_frames: window.pre_trigger_frames().into(),
            frames: Arc::new(frames),
        })
    }

    /// Whether these are its cameras, each of them once. They have to be sorted.
    fn has_cameras<'a>(&self, ids: impl IntoIterator<Item = &'a String>) -> bool {
        self.frames.keys().eq(ids)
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
            revisions: BTreeSet::from([0]),
            cameras: Cameras::Unopened,
            has_used_cameras: false,
            recovery: Recovery::None,
            tuning: Tuning::default(),
            is_recovering: false,
            is_restarting: false,
            is_faulty: false,
            disputed: BTreeSet::new(),
            settings: None,
            hardware: None,
            rejected: 0,
            recordings_directory: None,
            accepted: HashMap::new(),
            held_text_bytes: 0,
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
            None | Some(EventBody::ConfigurationApplied(_)) => true,
            Some(EventBody::Request(_)) => self.revisions.contains(&facts.configuration_revision),
            // It has the settings of its recording.
            Some(body) if body.segment().is_some() => true,
            Some(_) => facts.configuration_revision == self.revision,
        };
        agree(is_current, Conflict::Revision)
    }

    fn take(&mut self, facts: Facts, body: &EventBody) -> Result<(), Conflict> {
        match body {
            EventBody::Startup(startup) => self.open(facts.acquisition_index, startup),
            EventBody::TuningUnlocked(event) => self.unlock(event.explicit_restarts),
            EventBody::TuningRestarting(event) => self.restart_for_tuning(event),
            EventBody::TuningRoiContext(context) => self.roi_context(context),
            EventBody::TuningLocked(locked) => self.lock(locked),
            EventBody::TuningOperationFailed(failure) => {
                self.tuning.failed_open(self.cameras, &failure.action);
                Ok(())
            }
            EventBody::FrontGpioStartup(_) => {
                self.has_used_cameras = true;
                if self.cameras == Cameras::Unopened {
                    self.cameras = Cameras::FrontGpio;
                }
                fits(self.cameras != Cameras::Stopped)
            }
            EventBody::CameraTiming(_) | EventBody::IntegrityCounters(_) => self.use_cameras(),
            EventBody::HardwareConfiguration(hardware) => {
                let used = self.use_cameras();
                let mut ids = hardware.camera_ids.clone();
                ids.sort_unstable();
                let is_same = match &self.settings {
                    Some(settings) => settings.has_cameras(&ids),
                    None => *self.hardware.get_or_insert_with(|| ids.clone()) == ids,
                };
                let confirmed = self.tuning.hardware();
                self.compare_hardware(facts.acquisition_index, is_same && confirmed)
                    .and(used)
            }
            EventBody::AcknowledgementStartup(route) => self
                .use_cameras()
                .and(fits(route.validated))
                .and(self.tuning.acknowledgement()),
            EventBody::PreviewReady(preview) => self.has_directory(&preview.run_directory),
            EventBody::Lifecycle(lifecycle) => self.pass(lifecycle),
            EventBody::ConfigurationApplied(applied) => {
                self.change_settings(facts.configuration_revision, applied)
            }
            EventBody::Request(request) => match &request.decision {
                Decision::Accepted { segment, .. } => self.accept(segment),
                Decision::Rejected { .. } => {
                    self.rejected += 1;
                    fits(
                        self.tuning
                            .allows_outstanding(request.capacity.outstanding_segments),
                    )
                }
            },
            EventBody::IntegrityFault(fault) => {
                let judged = self.lose(&fault.fault.reason);
                match &fault.segment {
                    Some(segment) => judged.and(self.observe_recording(segment, body)),
                    None => judged,
                }
            }
            EventBody::FrameLoss(FrameLoss::Observed(_)) => self.lose("a frame was lost"),
            EventBody::AcquisitionStopped(stopped) => self.stop_cameras(stopped),
            EventBody::RecoveryStarted(recovery) => {
                let is_due = self.recovery == Recovery::Fault;
                self.is_recovering = true;
                self.recover(is_due, Recovery::Started, &recovery.fault.reason)
            }
            EventBody::RecoveryAcquisitionStopped(stopped) => {
                let is_due = self.recovery == Recovery::Started && self.cameras == Cameras::Stopped;
                let is_safe = has_stopped(stopped)
                    && self.tuning.allows_outstanding(stopped.outstanding_segments);
                self.recover(is_due && is_safe, Recovery::Closed, ENDLESS)
            }
            EventBody::RecoveryRestarting(restart) => {
                let index = self.advance_acquisition(restart.next_acquisition_index);
                let tuning = self.tuning.recover();
                self.is_restarting = true;
                let is_due = self.recovery == Recovery::Closed;
                let recovered = self.recover(is_due, Recovery::Restarting, ENDLESS);
                index.and(tuning).and(recovered)
            }
            EventBody::RecoveryRetry(_) => {
                if self.cameras == Cameras::FrontGpio {
                    self.cameras = Cameras::Unopened;
                }
                // Only the end of its recovery tells whether a later attempt worked.
                fits(self.is_recovering)
            }
            EventBody::RecoveryHistoryReady(ready) => {
                let has_history = self.has_history(ready.pre_trigger_frames)
                    && self.tuning.recovery_ready(ready.outstanding_segments);
                // Another thread can report the next fault before it.
                if self.recovery == Recovery::Fault {
                    return fits(has_history);
                }
                let is_due = self.recovery == Recovery::Restarting && has_history;
                self.recover(is_due, Recovery::Ready, ENDLESS)
            }
            EventBody::RecoveryComplete(complete) => {
                fits(
                    self.has_history(complete.pre_trigger_frames)
                        && self.tuning.recovery_ready(complete.outstanding_segments),
                )?;
                if self.tuning.unlocked() {
                    fits(!complete.trigger_gate_open && !complete.trigger_eligible)?;
                }
                self.is_recovering = false;
                self.is_restarting = false;
                if self.recovery == Recovery::Fault {
                    return Ok(());
                }
                fits(self.recovery == Recovery::Ready)?;
                self.recovery = Recovery::None;
                self.troubles.fault = None;
                Ok(())
            }
            EventBody::RecoveryCancelled(cancelled) => {
                if !is_from_operator(&cancelled.reason) {
                    let fault = &cancelled.episode.fault.reason;
                    self.troubles.stop_with(&cancelled.reason);
                    self.troubles.give_up_with(fault);
                    return self.fail(fault);
                }
                if !self.is_recovering {
                    // Nothing shows that the fault was over.
                    return fits(self.recovery == Recovery::Fault);
                }
                self.recovery = Recovery::Cancelled;
                self.is_recovering = false;
                self.troubles.fault = None;
                Ok(())
            }
            EventBody::RecoveryFailed(failure) => {
                self.troubles.recovery_failed(&failure.message);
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
                self.troubles.stop_with(&stop.reason);
                if stop.reason == StopReason::IntegrityFault {
                    return self.lose("the reason to stop was a fault");
                }
                Ok(())
            }
            EventBody::ShutdownComplete(shutdown) => self.end(shutdown),
            EventBody::TriggerEligibility(trigger) => {
                if trigger.eligible {
                    self.note_camera_use();
                    fits(!self.tuning.unlocked())?;
                }
                fits(self.tuning.allows_outstanding(trigger.outstanding_segments))
            }
            EventBody::PublicationMonitor(monitor) => {
                fits(self.tuning.allows_outstanding(monitor.outstanding_segments))
            }
            EventBody::ResourcePreflight(_)
            | EventBody::PreviewFailure(_)
            | EventBody::Notice(_)
            | EventBody::BoundaryUnavailable(_)
            | EventBody::TuningOverwrite(_)
            | EventBody::TuningReload(_)
            | EventBody::TuningRearmWaitingInput(_)
            | EventBody::TuningRoiSuggestion(_) => Ok(()),
            EventBody::WriterFailure(failure) => {
                self.troubles.writer_failed(&failure.error);
                self.observe_recording(&failure.segment, body)
            }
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

    fn advance_acquisition(&mut self, next: NonZeroU64) -> Result<(), Conflict> {
        let expected = self.acquisition.checked_add(1);
        self.acquisition = next;
        self.tuning.next_acquisition();
        self.cameras = Cameras::Unopened;
        self.is_faulty = false;
        agree(expected == Some(next), Conflict::Acquisition)
    }

    fn open(&mut self, acquisition: NonZeroU64, startup: &Startup) -> Result<(), Conflict> {
        let is_due = matches!(
            self.cameras,
            Cameras::Unopened | Cameras::FrontGpio | Cameras::Opening
        );
        let matches_snapshot = self.tuning.start(self.cameras, startup);
        self.cameras = Cameras::Running;
        self.has_used_cameras = true;
        let before = self.settings.take();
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
        let hardware = self.hardware.take();
        let is_same = self.settings.as_ref().is_some_and(|settings| {
            before.is_none_or(|before| before == *settings)
                && hardware.is_none_or(|ids| settings.has_cameras(&ids))
        });
        // Also if something else is wrong.
        let compared = self.compare_hardware(acquisition, is_same && matches_snapshot);
        self.has_directory(&startup.run_directory)?;
        self.contains(&startup.effective_configuration_path)?;
        agree(
            startup.configuration_path == self.configuration_path,
            Conflict::ConfigurationPath,
        )?;
        let run_id = self.run_id.get_or_insert_with(|| startup.run_id.clone());
        agree(*run_id == startup.run_id, Conflict::RunId)?;
        fits(is_due)?;
        compared
    }

    /// A late notice can confirm use after the acquisition has already stopped.
    fn note_camera_use(&mut self) {
        self.has_used_cameras = true;
        if matches!(self.cameras, Cameras::Unopened | Cameras::FrontGpio) {
            self.cameras = Cameras::Opening;
        }
    }

    fn use_cameras(&mut self) -> Result<(), Conflict> {
        self.note_camera_use();
        fits(self.cameras != Cameras::Stopped)
    }

    /// If its cameras are in doubt, so is every recording of the acquisition. It is
    /// that of the event, also if another one is running.
    fn compare_hardware(&mut self, acquisition: NonZeroU64, is_same: bool) -> Result<(), Conflict> {
        if !is_same {
            self.disputed.insert(acquisition);
            let captures = self.accepted.values_mut();
            captures
                .filter(|recording| recording.is_of(acquisition))
                .for_each(Recording::dispute);
        }
        agree(is_same, Conflict::Settings)
    }

    fn pass(&mut self, lifecycle: &Lifecycle) -> Result<(), Conflict> {
        match lifecycle.state {
            LifecycleState::FrameTriggerStopFailed => {
                self.note_camera_use();
                self.troubles.shut_down_with(RUNNING.into());
            }
            LifecycleState::FrameTriggersStopped
            | LifecycleState::HardwareReady
            | LifecycleState::Armed
            | LifecycleState::CapturingPost
            | LifecycleState::WriterBusy => self.note_camera_use(),
            // The cameras can still be closed.
            LifecycleState::Arming | LifecycleState::TuningDraining | LifecycleState::Other(_) => {}
        }
        let admits = lifecycle.state == LifecycleState::Armed
            || lifecycle.request_gate == Some(crate::RequestGate::Open);
        fits(!admits || !self.tuning.unlocked())
    }

    fn change_settings(
        &mut self,
        revision: u64,
        applied: &ConfigurationApplied,
    ) -> Result<(), Conflict> {
        let is_newer = revision > self.revision;
        self.revision = revision;
        self.revisions.insert(revision);
        // A recovery needs the history of the settings before.
        let is_due = !self.is_restarting && self.tuning.apply(self.cameras, applied);
        let before = self.settings.take();
        let settings = Settings::read(&applied.resolved_configuration);
        // Nobody knows which settings apply after a change that cannot be.
        self.settings = settings.filter(|settings| {
            is_newer
                && is_due
                && before.is_some_and(|before| settings.has_cameras(before.frames.keys()))
        });
        self.contains(&applied.snapshot)?;
        agree(is_newer, Conflict::Revision)?;
        fits(is_due)?;
        agree(self.settings.is_some(), Conflict::Settings)
    }

    /// Whether running cameras can have delivered all frames before a trigger.
    fn has_history(&self, frames: u64) -> bool {
        let settings = self.settings.as_ref();
        self.cameras == Cameras::Running
            && settings.is_some_and(|it| it.pre_trigger_frames == frames)
    }

    /// A fault comes from running cameras.
    fn lose(&mut self, reason: &str) -> Result<(), Conflict> {
        let is_due = self.use_cameras();
        self.fail(reason).and(is_due)
    }

    /// Notes a fault. It starts a new recovery, unless one is on its way that
    /// first has to stop the cameras or the operator did not wait for it. Whatever
    /// is being captured lacks a frame.
    fn fail(&mut self, reason: &str) -> Result<(), Conflict> {
        self.is_faulty = true;
        if matches!(
            self.recovery,
            Recovery::None | Recovery::Restarting | Recovery::Ready
        ) {
            self.recovery = Recovery::Fault;
        }
        if self.recovery != Recovery::Cancelled {
            self.troubles.fail_with(reason);
        }
        let acquisition = self.acquisition;
        let captures = self.accepted.values_mut();
        captures
            .filter(|recording| recording.is_captured_in(acquisition))
            .map(Recording::doubt)
            // All of them, also after the first conflict.
            .fold(Ok(()), Result::and)
    }

    fn recover(&mut self, is_due: bool, next: Recovery, reason: &str) -> Result<(), Conflict> {
        self.recovery = next;
        self.troubles.fail_with(reason);
        fits(is_due)
    }

    fn stop_cameras(&mut self, stopped: &AcquisitionStopped) -> Result<(), Conflict> {
        self.has_used_cameras = true;
        let closure = self.tuning.stop(self.cameras, stopped);
        self.cameras = Cameras::Stopped;
        // Repeats the faults, or tells one that has no event of its own.
        let judged = match stopped.integrity_faults.first() {
            Some(fault) => self.fail(&fault.reason),
            None if stopped.observation_losses > 0 => self.fail("frames were lost"),
            None => Ok(()),
        };
        match stopped.frame_triggers_stopped {
            Some(true) => {}
            Some(false) => self.troubles.shut_down_with(RUNNING.into()),
            None => self.troubles.shut_down_with(UNKNOWN.into()),
        }
        judged.and(closure)
    }

    fn end(&mut self, shutdown: &ShutdownComplete) -> Result<(), Conflict> {
        let used = self.has_used_cameras;
        // An interrupted open can need cleanup before the first camera event.
        // A confirmed stop then says nothing against the startup failure.
        if !used && has_stopped(&shutdown.stopped) {
            self.troubles
                .shut_down_with("the session stopped cameras that it never opened".into());
        } else if let Some(mut reason) = unsafe_outputs(&shutdown.stopped, used) {
            if !used && let Some(startup) = self.troubles.first() {
                reason.push_str(". ");
                reason.push_str(&startup.reason);
            }
            self.troubles.outputs_unsafe(reason);
        }
        let count = shutdown.stopped.outstanding_segments;
        if count > 0 {
            self.troubles.shut_down_with(format!(
                "the session ended with {count} outstanding segments"
            ));
        }
        let has_ended = matches!(self.cameras, Cameras::Unopened | Cameras::Stopped);
        // A session that reports trouble can have ended anywhere.
        fits(has_ended && self.tuning.can_end() || self.troubles.first().is_some())?;
        self.confirm(&shutdown.summary)?;
        // Older sessions could report a writer failure during recovery without
        // a typed failure or writer stop. A summary alone still ends normally.
        if shutdown.summary.publication_failures > 0 && self.troubles.first().is_some() {
            self.troubles.publication_failed();
        }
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
                let expected = self.settings.as_ref().map(|settings| &settings.frames);
                // All recordings with these settings share them.
                let new = expected.filter(|frames| Arc::strong_count(frames) == 1);
                let new = new.into_iter().flat_map(|frames| frames.keys());
                let new = new.map(|camera| camera.len() + 2 * size_of::<(String, u64)>());
                self.held_text_bytes += 2 * segment.event_id.as_str().len() + new.sum::<usize>();
                let expected = expected.cloned();
                slot.insert(Recording::new(number, segment, expected))
            }
        };
        if possible.is_err() || self.disputed.contains(&segment.capture_acquisition_index) {
            recording.dispute();
        }
        if self.is_faulty {
            possible = possible.and(recording.doubt());
        }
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
        fits(self.cameras == Cameras::Running && !self.tuning.unlocked())?;
        agree(self.settings.is_some(), Conflict::Settings)
    }

    /// An event about a recording that was not accepted proves that its request
    /// is missing. If it has another acquisition or other settings than the
    /// request, something else claims the same file.
    fn observe_recording(
        &mut self,
        segment: &SegmentRef,
        body: &EventBody,
    ) -> Result<(), Conflict> {
        let number = self.accepted.len();
        let (recording, known) = match self.accepted.entry(segment.event_id.clone()) {
            Slot::Occupied(slot) => {
                let recording = slot.into_mut();
                let is_same = recording.segment == *segment;
                (recording, agree(is_same, Conflict::Acceptance))
            }
            Slot::Vacant(slot) => {
                self.held_text_bytes += 2 * segment.event_id.as_str().len();
                let recording = slot.insert(Recording::new(number, segment, None));
                (recording, Err(Conflict::NeverAccepted))
            }
        };
        if known.is_err() {
            recording.dispute();
        }
        if let EventBody::CapacityReleased(release) = body {
            known?;
            return self
                .tuning
                .release(recording, number, release.capacity.outstanding_segments);
        }
        known.and(recording.observe(body))
    }

    /// About how much memory it takes to follow the session. The path of a recording
    /// is also its key.
    pub fn held_bytes(&self) -> usize {
        let steps = self.revisions.len() + self.disputed.len();
        self.held_text_bytes + self.accepted.len() * size_of::<(EventId, Recording)>() + 32 * steps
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
        use super::RecordingResult::{Failed, Incomplete, Invalid, Unproven, Valid};
        let mut counts = RecordingSummary {
            rejected: self.rejected,
            ..RecordingSummary::default()
        };
        for recording in self.accepted.values() {
            *match recording.result {
                Some(Valid) => &mut counts.saved_valid,
                Some(Invalid | Unproven) => &mut counts.saved_invalid,
                Some(Incomplete) => &mut counts.incomplete,
                Some(Failed) | None => &mut counts.publication_failures,
            } += 1;
        }
        counts
    }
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
fn unsafe_outputs(stopped: &Stopped, has_used_cameras: bool) -> Option<String> {
    let output = &stopped.acknowledgement_output;
    let is_unused =
        *output == AcknowledgementOutput::NotOpened && stopped.frame_triggers_stopped.is_none();
    if !has_used_cameras && is_unused {
        return None;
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
