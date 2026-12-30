//! One acquisition: from the start of the pulses until the cameras are closed.

mod ending;

use std::{collections::BTreeMap, mem, time::Duration};

use cam_recorder_camera_protocol::{
    BoundaryReading as RawReading, CameraError, CaptureFault, CaptureStart, CounterReport, Frame,
    InputSample, LinkErrorRise, MonotonicNanos, PulseReading as RawPulses, QuietBoundaries,
    StartCapture, StopCapture,
};
use cam_recorder_camera_supervisor::{Event as CameraEvent, Group};
use cam_recorder_config::Settings;
use cam_recorder_events::{
    ErrorType, EventBody, Fault, FaultEvidence, FrameIdSource, FrameSource, FrameStatus, HostNanos,
    LINK_ERROR_RISE_PREFIX, ObservationFault, PerCamera, ProcessResources, StopReason,
};
use cam_recorder_model::CameraName;
use cam_recorder_requests::{FrontInput, MonotonicNanos as RequestNanos};
use cam_recorder_segments::{AcquisitionStart, NotReady, Selector};
use cam_recorder_timing::{
    BoundaryReading, CameraDeliveries, CaptureId, PulseReading, QuietBoundary,
};

use super::{CameraOrder, Core, Disposition, Effect, Gate, faults::Found, since};
use crate::{
    counters::Counters,
    groups::{self, Deliveries},
    plan::Cameras,
};

/// If a message is so old when it arrives, the camera process knows that the recorder is behind
/// with reading. It leaves out readings of the pulse counter then.
const BEHIND: Duration = Duration::from_millis(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// The pulses were not started yet.
    Waiting,
    /// The camera process was asked to start and has not answered.
    Starting,
    Running,
    /// It was asked to stop and has not answered.
    Stopping,
    /// The counts of the end were judged. Nothing more is taken.
    Ended,
}

/// The first full history after a restart. Readings must cover its last image.
struct History {
    received: HostNanos,
    /// Camera work at that point, including groups delayed in transit.
    worked: Duration,
    reported_input_wait: bool,
}

impl History {
    fn awaits_pulses(&self, last: Option<HostNanos>) -> bool {
        last <= Some(self.received)
    }
}

pub(crate) struct Capture {
    pub id: CaptureId,
    phase: Phase,
    /// Until Started, the selector may still hold the previous comparison.
    selecting: bool,
    retried: bool,
    history: Option<History>,
    last_pulses: Option<HostNanos>,
    pub deliveries: Deliveries,
    pub counters: Counters,
    /// Camera-side rises for the stop event, separate from the board readings
    /// that can still be handed to writers.
    link_rises: PerCamera<BTreeMap<String, Option<i64>>>,
    /// What arrived before the counts from before the first pulse, in this order.
    early: Vec<CameraEvent>,
    /// The notice is immediate, but even before Started it proves an image arrived.
    waited_for_slot: bool,
    front_input: FrontInput,
    /// Whether somebody looks at the front input, or it is not enabled. Before that a request
    /// there would be missed.
    watches_input: bool,
    /// When the start was ordered.
    ordered: HostNanos,
    /// The pulse counter before the first pulse.
    pulses_before: u64,
    watch: Watch,
    /// Whether the last group already told why no other one follows.
    is_last_group_known: bool,
    /// The camera process is of no use any more, for this reason.
    lost: Option<(HostNanos, String)>,
    triggers_stopped: Option<bool>,
    queued: Result<BTreeMap<String, u64>, String>,
    resources: Option<ProcessResources>,
}

/// The longest times that the images had to wait for the session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pauses {
    /// Between two groups that the session took one after the other.
    pub between_groups: Duration,
    /// From the arrival of a group to the moment at which the session took it.
    pub before_a_group: Duration,
    pub(super) last_group: Option<HostNanos>,
}

impl Pauses {
    fn observe(&mut self, arrived: HostNanos, now: HostNanos) {
        if let Some(last) = self.last_group.replace(now) {
            self.between_groups = self.between_groups.max(since(last, now));
        }
        self.before_a_group = self.before_a_group.max(since(arrived, now));
    }
}

/// How often nobody looked at the front input, and for how long at most.
#[derive(Debug, Default)]
pub(crate) struct InputPauses {
    count: u64,
    longest: Duration,
}

impl InputPauses {
    pub fn notice(&self) -> Option<String> {
        let times = match self.count {
            0 => return None,
            1 => "once".to_owned(),
            count => format!("{count} times"),
        };
        Some(format!(
            "The front input was not read {times}, for up to {} ms, so a request may have been \
             missed.",
            self.longest.as_millis()
        ))
    }
}

/// How long something has not come that has to come again and again.
///
/// The images tell the time: a reading is overdue once so many images came after it that the
/// camera process must have been at work for longer than the limit. All messages come in one
/// queue, so it makes no difference how busy this session is or how late it looks.
#[derive(Clone, Copy, Debug, Default)]
struct Watch {
    /// How long the camera process has been at work, as its groups show.
    worked: Duration,
    /// When the last group was finished.
    group: Option<MonotonicNanos>,
    /// What `worked` was at the last good reading of the pulse counter.
    pulses: Duration,
    /// The same for the front input.
    input: Duration,
}

impl Watch {
    fn group(&mut self, finished: MonotonicNanos, arrived: MonotonicNanos, limit: Duration) {
        let Some(last) = self.group.replace(finished) else {
            return;
        };
        // After a longer pause nobody knows whether the camera process was at work, for example
        // because the whole computer stood still. The readings get the time to follow.
        let step = finished.since(last).min(limit / 2);
        self.worked += step;
        if arrived.since(finished) > BEHIND {
            // Nobody has to wait for readings that may have been left out.
            self.pulses += step;
        }
    }

    /// What `worked` is at this time, as far as anybody knows.
    fn worked_until(&self, time: MonotonicNanos, limit: Duration) -> Duration {
        let since = self.group.map_or(Duration::ZERO, |group| time.since(group));
        self.worked + since.min(limit / 2)
    }

    fn is_overdue(&self, read: Duration, limit: Duration) -> bool {
        self.worked.saturating_sub(read) > limit
    }
}

impl Capture {
    pub fn new(id: CaptureId, cameras: &Cameras, settings: &Settings, now: HostNanos) -> Self {
        let recording = &settings.recording;
        Self {
            id,
            phase: Phase::Waiting,
            selecting: false,
            retried: false,
            history: None,
            last_pulses: None,
            deliveries: Deliveries::new(cameras),
            counters: Counters::new(cameras),
            link_rises: BTreeMap::new(),
            early: Vec::new(),
            waited_for_slot: false,
            front_input: FrontInput::new(
                recording.front_gpio_active_edge,
                recording.front_gpio_debounce_ms,
            ),
            watches_input: !recording.front_gpio_enabled,
            ordered: now,
            pulses_before: 0,
            watch: Watch::default(),
            is_last_group_known: false,
            lost: None,
            triggers_stopped: None,
            queued: Err("the acquisition did not end as usual".into()),
            resources: None,
        }
    }

    /// Whether pulses come or are about to, and nobody has asked for their end.
    pub fn is_wanted(&self) -> bool {
        matches!(self.phase, Phase::Starting | Phase::Running)
    }

    pub(super) fn running(&self) -> bool {
        self.phase == Phase::Running
    }

    pub fn waiting(&self) -> bool {
        self.phase == Phase::Waiting
    }

    pub fn has_ended(&self) -> bool {
        self.phase == Phase::Ended
    }

    pub fn lost_at(&self) -> Option<HostNanos> {
        self.lost.as_ref().map(|(at, _)| *at)
    }

    pub fn is_lost(&self) -> bool {
        self.lost.is_some()
    }

    /// Only counter reports can precede a start that failed without an image or pulse.
    fn failed_before_images(&self) -> bool {
        self.phase == Phase::Starting
            && !self.is_lost()
            && !self.waited_for_slot
            && self
                .early
                .iter()
                .all(|event| matches!(event, CameraEvent::Counters(_)))
    }

    pub fn watches_input(&self) -> bool {
        self.watches_input
    }

    /// Whether nothing can be found out any more about images that were received at this time.
    /// Until then a counter of the board may have seen a loss that nobody knows of.
    pub fn is_settled(&self, received: HostNanos) -> bool {
        let counted = self.counters.counted_until();
        self.has_ended() || counted.is_some_and(|counted| counted > received)
    }

    /// The groups that every counter has shown everything about.
    fn counted_groups(&self) -> u64 {
        self.counters
            .counted_until()
            .map_or(0, |at| self.deliveries.groups_before(at))
    }

    /// What comes after the end, or from a capture that is given up, belongs to no recording.
    fn takes_evidence(&self) -> bool {
        self.selecting && matches!(self.phase, Phase::Running | Phase::Stopping)
    }
}

impl Core {
    pub(super) fn filling(&self) -> bool {
        (self.disposition == Disposition::Recovering
            || self.disposition == Disposition::Recording
                && matches!(self.gate, Gate::Arming | Gate::Locking))
            && self.capture.is_wanted()
            && self.faults.is_empty()
            && !self.capture.is_lost()
    }

    pub(super) fn waiting_for_slot(&self) -> bool {
        let capacity = self.capacity();
        self.filling()
            && self.capture.history.is_some()
            && capacity.outstanding_segments == capacity.recording_capacity.get()
    }

    pub(super) fn note_history(&mut self) {
        if self.filling()
            && self.capture.selecting
            && self.capture.history.is_none()
            && self.selector.as_ref().is_some_and(Selector::history_ready)
        {
            self.capture.history = Some(History {
                received: self.capture.deliveries.last_received,
                worked: self.capture.watch.worked,
                reported_input_wait: false,
            });
            if self.disposition == Disposition::Recovering {
                self.history_ready();
            }
        }
    }

    /// Ask last, after this acquisition's history and counter requirements.
    fn can_arm(&mut self) -> bool {
        if !self.filling() || self.reservations_pending() || !self.pulse.is_idle() {
            return false;
        }
        if self.capture.watches_input() {
            return true;
        }
        if !self.gate.stays_unlocked()
            && !self.waiting_for_slot()
            && let Some(history) = &mut self.capture.history
            && !history.reported_input_wait
            && let Some(tuning) = &mut self.tuning
        {
            history.reported_input_wait = true;
            tuning.waiting_for_input();
        }
        false
    }

    /// The initial selector starts open. Allow reservation as soon as the
    /// history and input are ready, even with more camera messages waiting.
    /// Commitment still waits for the queue, and publication for counters.
    pub(super) fn arm_initial(&mut self) {
        if self.gate == Gate::Arming
            && self.disposition == Disposition::Recording
            && self.capture.history.is_some()
            && self.selector.as_ref().is_some_and(Selector::is_eligible)
            && self.can_arm()
        {
            self.capture.history = None;
            self.locked();
        }
    }

    /// Only when the camera queue is empty. Later groups keep refreshing the
    /// history, but each counter only has to pass its first full boundary.
    /// They can do so in different reports. Each has its own timeout.
    pub(super) fn reopen(&mut self) {
        let Some(history) = &self.capture.history else {
            return;
        };
        let recovering = self.disposition == Disposition::Recovering;
        if !(recovering || self.gate == Gate::Locking)
            || history.awaits_pulses(self.capture.last_pulses)
            || self.capture.counters.counted_until() <= Some(history.received)
            || !self.can_arm()
        {
            return;
        }
        let Some(selector) = &mut self.selector else {
            return;
        };
        match selector.reopen(self.now) {
            Ok(()) => {
                if self.gate.stays_unlocked() {
                    // Unlock may have arrived after the fault. The selector
                    // then just reopened into Open, with admission still shut
                    // here. Otherwise it already returned to tuning.
                    self.drain_selector();
                } else {
                    self.locked();
                }
                if recovering && !self.is_stopping() {
                    self.recovered();
                }
            }
            Err(NotReady::HistoryNotFull | NotReady::NoFreeSlot) => {}
            Err(error) => self.fail(ErrorType::Acquisition, error.to_string()),
        }
    }

    pub(super) fn start_if_waiting(&mut self) {
        if !self.capture.waiting() {
            return;
        }
        if self.is_stopping() {
            self.capture.phase = Phase::Ended;
            return;
        }
        if self.capture.retried {
            self.acquisition_notice(format!(
                "The cameras were started a second time, because {}.",
                CameraError::UnsettledBaseline
            ));
        }
        self.capture.phase = Phase::Starting;
        self.capture.ordered = self.now;
        let recording = &self.plan.revision.settings().recording;
        let order = CameraOrder::Start(StartCapture {
            group_limit: self.cameras.deadline,
            quiet: self.cameras.quiet,
            pulse_reading_interval: self.cameras.reading_interval,
            watch_front_input: recording.front_gpio_enabled,
        });
        self.effects.push_back(Effect::Cameras(order));
    }

    /// The pulses go on until the last accepted recording has its images. After a fault no
    /// recording is open any more.
    pub(super) fn stop_pulses(&mut self) {
        if self.capture.is_lost() || self.selector.as_ref().is_some_and(Selector::is_capturing) {
            return;
        }
        match self.capture.phase {
            Phase::Waiting => self.capture.phase = Phase::Ended,
            Phase::Starting | Phase::Running => {
                if !self.pulse.is_idle() {
                    self.waiting_for_pulse = Some(self.now);
                }
                self.capture.phase = Phase::Stopping;
                self.order_stop();
            }
            Phase::Stopping | Phase::Ended => {}
        }
    }

    fn order_stop(&mut self) {
        let order = CameraOrder::Stop(StopCapture {
            limit: self.plan.limits.final_counts,
        });
        let effects = &mut self.effects;
        let mut send = || effects.push_back(Effect::Cameras(order));
        match self.selector.as_mut().filter(|_| self.capture.selecting) {
            Some(selector) => selector.stop_generator(self.now, send),
            None => send(),
        }
    }

    /// The selector still belongs to the previous acquisition. Its presence
    /// distinguishes a restart from the first start even after cancellation.
    fn unconfirmed_restart(&self) -> bool {
        self.selector.is_some() && !self.capture.selecting
    }

    fn cancelling_restart(&self) -> bool {
        self.unconfirmed_restart() && (self.capture.phase == Phase::Stopping || self.is_stopping())
    }

    pub(super) fn capture_event(&mut self, event: CameraEvent) {
        let is_early = !self.capture.selecting
            && matches!(self.capture.phase, Phase::Starting | Phase::Stopping);
        match event {
            CameraEvent::Started(result) => self.started(result),
            CameraEvent::Stopped(result) => self.stopped(result),
            CameraEvent::AcknowledgementRaised(result) => self.raised(result),
            CameraEvent::AcknowledgementLowered(result) => self.lowered(result),
            CameraEvent::LinkErrors(errors) => {
                self.link_errors(&errors);
                self.links_received();
            }
            CameraEvent::BoundaryFound { request } => self.boundary_found(request),
            CameraEvent::SlotWait => {
                self.capture.waited_for_slot = true;
                self.acquisition_notice(format!(
                    "The camera process waited at least {} ms for a free image slot. \
                     Pre-trigger history and recordings being written can hold slots.",
                    cam_recorder_camera_protocol::SLOT_WAIT_THRESHOLD.as_millis()
                ));
            }
            CameraEvent::InputFailed(error) => self.fail(
                ErrorType::Hardware,
                format!("Front GPI polling failed: {error}"),
            ),
            // The input can run for the whole baseline wait. Its debounce
            // state is bounded and the closed gate refuses every request.
            CameraEvent::Input(samples) => self.front_samples(&samples),
            CameraEvent::InputPaused { from, to } => {
                let length = since(HostNanos(from.0), HostNanos(to.0));
                self.input_pauses.count += 1;
                self.input_pauses.longest = self.input_pauses.longest.max(length);
            }
            // The helper may send its last counter before answering Start.
            // Neither that reading nor an image can belong to the old revision.
            _ if is_early && self.cancelling_restart() => {}
            event if is_early && (self.awaiting_lock_start() || self.awaiting_change_start()) => {
                // A faulty helper must not grow the pre-start queue indefinitely.
                if self.capture.early.len() >= 256 {
                    self.start_failed(
                        ErrorType::Hardware,
                        "Too many readings before the camera start reply.".into(),
                    );
                } else {
                    self.capture.early.push(event);
                }
            }
            // They belong to before and after the capture.
            CameraEvent::Opened(_) | CameraEvent::PoolReturned(_) => {}
            // The first one is from before the pulses and needs nothing else.
            CameraEvent::Counters(report)
                if is_early && self.capture.counters.counted_until().is_none() =>
            {
                self.counted(&report);
            }
            event if is_early => self.capture.early.push(event),
            _ if !self.capture.takes_evidence() => {}
            CameraEvent::Counters(report) => self.counted(&report),
            CameraEvent::Group(group) => {
                self.group(&group);
                self.watch_readings();
                self.note_history();
            }
            CameraEvent::Pulses(reading) => self.pulses(&reading),
            CameraEvent::Fault(fault) => self.capture_fault(&fault),
        }
    }

    fn started(&mut self, result: Result<CaptureStart, CameraError>) {
        let start = match result {
            Ok(start) => start,
            Err(CameraError::UnsettledBaseline)
                if !self.is_stopping()
                    && !self.capture.retried
                    && self.capture.failed_before_images() =>
            {
                // Only this answer confirms that acquisition already stopped without
                // an image. Start afresh, including the counters and the front input.
                // Wait for the next input check before starting again.
                let settings = self.capture_revision().settings();
                let id = CaptureId(self.capture.id.0 + 1);
                self.capture = Capture::new(id, &self.cameras, settings, self.now);
                self.capture.retried = true;
                return;
            }
            Err(error) => {
                // With a clean refusal there are no pulses to compare. Any
                // early image, fault or lost process rules out restoration.
                if self.capture.failed_before_images()
                    && matches!(
                        error,
                        CameraError::Failed(_)
                            | CameraError::NotPossibleNow(_)
                            | CameraError::UnsettledBaseline
                    )
                    && self.refused_change_start(format!("The cameras cannot be started: {error}"))
                {
                    self.capture.early.clear();
                    self.capture.phase = Phase::Ended;
                    return;
                }
                self.capture.early.clear();
                if self.capture.phase == Phase::Stopping
                    && matches!(
                        error,
                        CameraError::UnsettledBaseline | CameraError::NotPossibleNow(_)
                    )
                {
                    // A queued stop can cancel the start before the first pulse.
                    // Its own reply will say that no capture is running.
                    self.capture.phase = Phase::Ended;
                    return;
                }
                // Otherwise the answer to the stop follows.
                if self.capture.phase == Phase::Starting {
                    self.capture.phase = Phase::Ended;
                }
                self.start_failed(
                    ErrorType::Hardware,
                    format!("The cameras cannot be started: {error}"),
                );
                return;
            }
        };
        if self.cancelling_restart() {
            self.capture.early.clear();
            return;
        }
        if let Err(reason) = self.begin_selection(&start.boundaries) {
            self.capture.early.clear();
            if self.capture.phase != Phase::Stopping {
                self.start_failed(
                    ErrorType::Acquisition,
                    format!("No recording could be proven to be complete, because {reason}."),
                );
            }
            return;
        }
        if self.capture.phase == Phase::Starting {
            self.capture.phase = Phase::Running;
            // Do not charge camera startup to the disk or restart the wait
            // if another acquisition fails before we can rearm.
            if self.disposition == Disposition::Recovering && self.reservations_pending() {
                self.reservation_wait_since.get_or_insert(self.now);
            }
        }
        self.confirm_lock_start();
        if !self.confirm_change_start() {
            // The controller refused this start. Never publish evidence for
            // an acquisition whose revision was not installed.
            self.capture.early.clear();
            self.capture.selecting = false;
            return;
        }
        for event in mem::take(&mut self.capture.early) {
            self.capture_event(event);
        }
    }

    fn start_failed(&mut self, kind: ErrorType, message: String) {
        self.request_shutdown(StopReason::IntegrityFault);
        self.fail(kind, message);
    }

    /// Takes the counts from before the first pulse, or says why they are of no use.
    fn begin_selection(&mut self, boundaries: &QuietBoundaries) -> Result<(), String> {
        let (baseline, pulses) = self.quiet_boundary(boundaries)?;
        let start = AcquisitionStart {
            capture: self.capture.id,
            window: self.capture_revision().settings().recording.window,
            frame_rate: self.cameras.rate,
            cameras: self.cameras.timings.clone(),
            baseline,
            baseline_read: self.capture.ordered,
        };
        self.capture.pulses_before = pulses;
        if let Some(selector) = &mut self.selector {
            selector.restart(start).map_err(|error| error.to_string())?;
            self.capture.selecting = true;
            return Ok(());
        }
        let mut selector = Selector::new(
            self.cameras.ids.clone(),
            self.capacity().recording_capacity,
            self.managed || self.plan.revision.settings().recording.auto_recovery,
            self.now,
            start,
        )
        .map_err(|error| error.to_string())?;
        self.capture.selecting = true;
        if self.is_stopping() {
            selector.stop();
        } else if self.gate == Gate::Draining {
            selector.begin_tuning().map_err(|error| error.to_string())?;
        }
        if self.capture.phase == Phase::Stopping {
            selector.stop_generator(self.now, || ());
        }
        self.selector = Some(selector);
        Ok(())
    }

    /// The counts if they are final, with the raw number of pulses.
    fn quiet_boundary(&self, boundaries: &QuietBoundaries) -> Result<(QuietBoundary, u64), String> {
        if !boundaries.settled() {
            let reason = boundaries.failure().map(ToString::to_string);
            let reason = reason.unwrap_or_else(|| "images were still on their way".into());
            return Err(format!("the counts without pulses are not final: {reason}"));
        }
        let earlier = boundaries.earlier.as_ref().unwrap_or(&boundaries.later);
        let earlier = self.boundary(earlier)?;
        let later = self.boundary(&boundaries.later)?;
        let pulses = later.pulse_count;
        let boundary = QuietBoundary::settled(&earlier, later)
            .map_err(|unsettled| unsettled.summary(&self.cameras.ids))?;
        Ok((boundary, pulses))
    }

    fn boundary(&self, reading: &RawReading) -> Result<BoundaryReading, String> {
        let text = |error: &CameraError| error.to_string();
        let mut cameras = Vec::new();
        for name in &self.cameras.names {
            let counts = reading.cameras.get(name);
            let counts = counts.ok_or_else(|| format!("{name} was not counted"))?;
            cameras.push(CameraDeliveries {
                received: counts.received,
                queued: *counts.queued.as_ref().map_err(text)?,
            });
        }
        Ok(BoundaryReading {
            capture: self.capture.id,
            pulse_count: *reading.pulse_count.as_ref().map_err(text)?,
            cameras,
        })
    }

    fn group(&mut self, group: &Group) {
        let mut found = self.lost_before_the_first_image(group);
        let Some(selector) = &mut self.selector else {
            return;
        };
        self.pauses.observe(HostNanos(group.arrived.0), self.now);
        let capture = &mut self.capture;
        let limit = self.plan.limits.counters;
        capture.watch.group(group.finished, group.arrived, limit);
        capture.counters.first_group_received();
        let is_delivered = |frame: &Frame| matches!(frame, Frame::Delivered(_));
        let complete = group.frames.values().all(is_delivered);
        capture.is_last_group_known = !complete;
        if complete {
            capture.deliveries.recent.observe(
                group.copy_ns,
                group.slot_ns,
                self.now.0.saturating_sub(group.arrived.0),
            );
        }
        let losses = groups::losses(&self.cameras, &capture.deliveries, &group.frames);
        let group = capture.deliveries.take(&self.cameras, capture.id, group);
        // It has the name of this capture, so it is not refused.
        let Ok(observed) = selector.observe(group) else {
            return;
        };
        if let Some(recording) = self.recordings.last_mut()
            && (observed.window_complete || selector.is_capturing())
        {
            recording.last_received = capture.deliveries.last_received;
        }
        found.extend(observed.faults.into_iter().map(Found::applied));
        self.found_with_losses(found, losses);
        if let Some(growth) = self.capture.deliveries.new_receipt_lag() {
            self.acquisition_notice(format!(
                "The recorder is falling behind image transfers. The delay grew by at least \
                 {growth:?}. If this continues, driver buffers may fill and images may be lost. \
                 Check system load and the frame rate."
            ));
        }
    }

    fn pulses(&mut self, reading: &RawPulses) {
        let (Some(selector), Ok(pulse_count)) = (&mut self.selector, &reading.count) else {
            return;
        };
        let result = selector.read_pulses(PulseReading {
            capture: self.capture.id,
            pulse_count: *pulse_count,
            began: HostNanos(reading.began.0),
            ended: HostNanos(reading.ended.0),
        });
        // An error proves nothing. If no better reading comes, the watch notices that.
        if let Ok(fault) = result {
            self.capture.last_pulses = Some(HostNanos(reading.began.0));
            let watch = &mut self.capture.watch;
            watch.pulses = watch.worked_until(reading.ended, self.plan.limits.counters);
            self.found(fault.into_iter().map(Found::applied).collect());
        }
    }

    fn counted(&mut self, report: &CounterReport) {
        let capture = &mut self.capture;
        let now = MonotonicNanos(self.now.0);
        let worked = capture.watch.worked_until(now, self.plan.limits.counters);
        let findings = capture.counters.observe(&self.cameras, report, worked);
        let faults = findings.faults.into_iter();
        let faults = faults.map(|(fault, since)| {
            Found::from_group(fault, capture.deliveries.groups_before(since))
        });
        let faults = faults.collect();
        if let Some(counted) = capture.counters.counted_until() {
            capture.deliveries.forget_before(counted);
        }
        self.found(faults);
        self.log(EventBody::IntegrityCounters(findings.event));
        self.log_timing();
    }

    /// The camera process delivers no more groups.
    fn capture_fault(&mut self, fault: &CaptureFault) {
        if self.managed
            && (!running_error(fault.error())
                || fault.images().any(|(name, image)| {
                    !self.cameras.names.contains(&name) || !running_error(&image.error)
                }))
        {
            self.fail(ErrorType::Hardware, fault.error().to_string());
        }
        let is_known = mem::replace(&mut self.capture.is_last_group_known, true);
        if !is_known && !self.failed_group(fault) {
            let received = self.received_groups();
            let fault = acquisition_error(fault.error().to_string(), ErrorType::Hardware);
            self.found(vec![Found::from_group(fault, received)]);
        }
        // A damaged image alone does not end a window, but this one waits for images that
        // nobody sends any more.
        if self.selector.as_ref().is_some_and(Selector::is_capturing) {
            let known = self.faults.last().cloned();
            let known = known.unwrap_or_else(|| {
                acquisition_error(fault.error().to_string(), ErrorType::Hardware)
            });
            let group = self.received_groups().saturating_sub(1);
            self.found(vec![Found::from_group(known, group)]);
        }
    }

    /// Takes images of which none can be used. Their group was not sent, but every image counts
    /// for the comparison with the pulses. Returns whether there was one.
    fn failed_group(&mut self, fault: &CaptureFault) -> bool {
        let images: BTreeMap<_, _> = fault.images().collect();
        let Some(selector) = self.selector.as_mut().filter(|_| !images.is_empty()) else {
            return false;
        };
        let (cameras, id) = (&self.cameras, self.capture.id);
        let deliveries = &mut self.capture.deliveries;
        let frames = images
            .iter()
            .map(|(&name, &image)| (name, Frame::Failed(image.clone())));
        let losses = groups::losses(cameras, deliveries, &frames.collect());
        let group = deliveries.take_failed(cameras, id, &images, self.now);
        if let Ok(observed) = selector.observe(group) {
            let found = observed.faults.into_iter().map(Found::applied);
            self.found_with_losses(found.collect(), losses);
        }
        true
    }

    fn received_groups(&self) -> u64 {
        self.selector.as_ref().map_or(0, Selector::received_groups)
    }

    /// Notices that readings are missing although images came all the time. If those do not come
    /// either, the camera process or its supervisor ends the capture.
    fn watch_readings(&mut self) {
        let limit = self.plan.limits.counters;
        let watch = self.capture.watch;
        let is_overdue = |read| watch.is_overdue(read, limit);
        if self.capture.phase != Phase::Running {
            return;
        }
        let recording = &self.plan.revision.settings().recording;
        if recording.front_gpio_enabled && !self.is_stopping() && is_overdue(watch.input) {
            // The images are as good as before, so this concerns no recording.
            let limit = limit.as_secs_f64();
            let reason = format!("The front input could not be read for {limit} s.");
            self.fail(ErrorType::Timeout, reason);
            return;
        }
        // The camera process may skip readings while messages are delayed.
        // Recovery still needs one after history filled, even if every group is late.
        let missing_proof = self.capture.history.as_ref().is_some_and(|history| {
            history.awaits_pulses(self.capture.last_pulses) && is_overdue(history.worked)
        });
        let overdue = self.capture.counters.overdue(&self.cameras, is_overdue);
        let (what, first_group) = if let Some(what) = overdue {
            (what, self.capture.counted_groups())
        } else if missing_proof || is_overdue(watch.pulses) {
            // What it has not proven yet is not valid anyway.
            ("the pulse counter".into(), self.received_groups())
        } else {
            return;
        };
        let reason = format!("{what} could not be read for {} s", limit.as_secs_f64());
        let fault = acquisition_error(reason, ErrorType::Timeout);
        self.found(vec![Found::from_group(fault, first_group)]);
    }

    /// Images that the driver lost before the first one of a camera. The selector cannot see
    /// that, because it compares each frame with the one before.
    fn lost_before_the_first_image(&self, group: &Group) -> Vec<Found> {
        let first_group = self.received_groups();
        let cameras = self.cameras.names.iter().zip(&self.cameras.ids);
        let cameras = cameras.zip(&self.capture.deliveries.numbers);
        let lost = cameras.filter_map(|((name, id), number)| match group.frames.get(name) {
            Some(Frame::Delivered(facts)) if number.is_none() && facts.missing_before > 0 => {
                let reason = "images were lost before the first one that arrived";
                let fault = lost_images(id, reason, facts.missing_before, None);
                Some(Found::from_group(fault, first_group))
            }
            _ => None,
        });
        lost.collect()
    }

    fn front_samples(&mut self, samples: &[InputSample]) {
        if samples.is_empty() {
            return;
        }
        self.capture.watches_input = true;
        let now = MonotonicNanos(self.now.0);
        let watch = &mut self.capture.watch;
        watch.input = watch.worked_until(now, self.plan.limits.counters);
        for sample in samples {
            let sample = cam_recorder_requests::InputSample {
                at: RequestNanos(sample.at.0),
                high: sample.high,
            };
            if let Some(request) = self.capture.front_input.observe(sample) {
                self.requested(request);
            }
        }
    }

    /// The cameras count these on their own side. They need not have damaged an image, but
    /// they come from a bad connection.
    fn link_errors(
        &mut self,
        errors: &BTreeMap<CameraName, Result<Vec<LinkErrorRise>, CameraError>>,
    ) {
        for index in 0..self.cameras.names.len() {
            let Some(Ok(rises)) = errors.get(&self.cameras.names[index]) else {
                continue;
            };
            let id = &self.cameras.ids[index];
            let mut count = 0_u128;
            for rise in rises {
                let Ok(errors) = rise.errors else {
                    continue;
                };
                count += u128::from(errors);
                if let Ok(value) = i64::try_from(errors) {
                    let key = format!("{LINK_ERROR_RISE_PREFIX}{}", rise.counter);
                    let values = self.capture.link_rises.entry(id.clone()).or_default();
                    values.insert(key, Some(value));
                }
            }
            if count > 0 {
                self.acquisition_notice(format!(
                    "Camera {id} counted {count} errors on its connection. Check its cable, \
                     connector and port."
                ));
            }
        }
    }
}

fn running_error(error: &CameraError) -> bool {
    matches!(
        error,
        CameraError::Failed(_) | CameraError::CamerasMissing { .. }
    )
}

fn lost_images(camera: &str, reason: &str, count: u64, before: Option<u64>) -> Fault {
    Fault {
        reason: reason.into(),
        evidence: FaultEvidence::FailedObservation(ObservationFault {
            camera_id: camera.into(),
            previous_frame_id: before,
            frame_id: None,
            source: FrameSource::FramegrabberSdk,
            frame_id_source: FrameIdSource::SdkDmaNumber,
            status: FrameStatus::Dropped,
            error_code: None,
            error_description: Some(format!("{count} images were lost")),
        }),
    }
}

fn acquisition_error(reason: String, error_type: ErrorType) -> Fault {
    Fault {
        reason,
        evidence: FaultEvidence::AcquisitionError { error_type },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: u64 = 1_000_000_000;
    const LIMIT: Duration = Duration::from_secs(5);

    #[test]
    fn a_slot_wait_only_logs_a_notice() {
        let (mut core, _run, _log, _root) = crate::tests::for_control_turn();
        assert!(core.eligible);
        let last = core.capture.watch.group;
        core.camera(CameraEvent::SlotWait, core.now);
        let Some(Effect::Log(event, None)) = core.next_effect() else {
            panic!("missing slot wait notice");
        };
        assert!(matches!(&event.body, EventBody::Notice(notice)
            if notice.message.contains("at least 10 ms for a free image slot")));
        assert!(core.next_effect().is_none());
        assert_eq!(core.capture.watch.group, last);
        assert!(core.eligible);
    }

    /// What happens to the messages of an acquisition with one image per second.
    #[derive(Clone, Copy)]
    enum Case {
        Usual,
        /// The recorder takes no messages in these seconds. No pulses are read then.
        RecorderStopped(u64, u64),
        /// Neither program runs in these seconds.
        BothStopped(u64, u64),
        /// No pulses are read from then on.
        Hanging(u64),
    }

    /// The second at which the pulse counter is overdue, if that happens within a minute.
    /// Each reading takes `call`.
    fn overdue(case: Case, call: u64) -> Option<u64> {
        let is_within =
            |at: u64, from: u64, until: u64| (from * SECOND..until * SECOND).contains(&at);
        let is_read = |at: &u64| match case {
            Case::Usual => true,
            Case::RecorderStopped(from, until) | Case::BothStopped(from, until) => {
                !is_within(*at, from, until)
            }
            Case::Hanging(from) => *at < from * SECOND,
        };
        let every = call.max(618 * SECOND / 1000);
        let begun = (0..100).map(|index| SECOND / 3 + index * every);
        let read: Vec<_> = begun.filter(is_read).map(|at| at + call).collect();
        let mut watch = Watch::default();
        let mut last = 0;
        for second in 1..60 {
            let finished = second * SECOND;
            let arrived = match case {
                Case::BothStopped(from, until) if is_within(finished, from, until) => continue,
                Case::RecorderStopped(from, until) if is_within(finished, from, until) => {
                    until * SECOND
                }
                _ => finished + 100_000,
            };
            for at in read.iter().filter(|at| (last..finished).contains(at)) {
                watch.pulses = watch.worked_until(MonotonicNanos(*at), LIMIT);
            }
            last = finished;
            watch.group(MonotonicNanos(finished), MonotonicNanos(arrived), LIMIT);
            if watch.is_overdue(watch.pulses, LIMIT) {
                return Some(second);
            }
        }
        None
    }

    /// The images come every 1.75 s, so the last one was a while before the reading.
    #[test]
    fn the_time_before_a_reading_does_not_count_against_the_next_one() {
        let mut watch = Watch::default();
        let mut read = Duration::ZERO;
        for quarter in [0, 7, 14, 21] {
            let finished = MonotonicNanos(quarter * SECOND / 4);
            watch.group(finished, finished, LIMIT);
            assert!(!watch.is_overdue(read, LIMIT), "{watch:?}");
            if quarter == 0 {
                read = watch.worked_until(MonotonicNanos(SECOND), LIMIT);
            }
        }
        let late = MonotonicNanos(7 * SECOND);
        watch.group(late, late, LIMIT);
        assert!(watch.is_overdue(read, LIMIT), "{watch:?}");
    }

    #[test]
    fn only_a_reading_that_does_not_come_is_overdue_at_1_hz() {
        for call in [0, SECOND] {
            assert_eq!(overdue(Case::Usual, call), None);
            assert_eq!(overdue(Case::RecorderStopped(10, 19), call), None);
            assert_eq!(overdue(Case::BothStopped(10, 40), call), None);
            let noticed = overdue(Case::Hanging(20), call);
            assert!(
                noticed.is_some_and(|at| (25..28).contains(&at)),
                "{noticed:?}"
            );
        }
    }
    #[test]
    fn explicit_refusals_are_not_delivery_faults() {
        assert!(running_error(&CameraError::failed("any text")));
        assert!(!running_error(&CameraError::NotPossibleNow(
            "any text".into()
        )));
        assert!(!running_error(&CameraError::SettingDiffers {
            camera: None,
            setting: String::new(),
            requested: String::new(),
            actual: String::new(),
        }));
    }
}
