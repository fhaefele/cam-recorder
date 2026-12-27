//! One acquisition: from the start of the pulses until the cameras are closed.

mod ending;

use std::{collections::BTreeMap, mem, time::Duration};

use cam_recorder_camera_protocol::{
    BoundaryReading as RawReading, CameraError, CaptureFault, CaptureStart, CounterReport, Frame,
    InputSample, LinkErrorRise, PulseReading as RawPulses, QuietBoundaries, StartCapture,
    StopCapture,
};
use cam_recorder_camera_supervisor::{Event as CameraEvent, Group};
use cam_recorder_config::Settings;
use cam_recorder_events::{
    ErrorType, EventBody, Fault, FaultEvidence, FrameIdSource, FrameSource, FrameStatus, HostNanos,
    ObservationFault, ProcessResources,
};
use cam_recorder_model::CameraName;
use cam_recorder_requests::{FrontInput, MonotonicNanos};
use cam_recorder_segments::{AcquisitionStart, Selector};
use cam_recorder_timing::{
    BoundaryReading, CameraDeliveries, CaptureId, PulseReading, QuietBoundary,
};

use super::{CameraOrder, Core, Effect, faults::Found};
use crate::{counters::Counters, groups::Deliveries, plan::Cameras};

/// If the session did not catch up for this long, the recorder itself was away, for example
/// because the computer slept.
const AWAY: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// The pulses were not started yet.
    Waiting,
    /// The camera process was asked to start and has not answered.
    Starting,
    Running,
    /// It was asked to stop and has not answered.
    Stopping,
    /// The counts from before the first pulse were of no use, so the capture is stopped to
    /// start another one.
    Restarting,
    /// The counts of the end were judged. Nothing more is taken.
    Ended,
}

pub(crate) struct Capture {
    pub id: CaptureId,
    phase: Phase,
    pub deliveries: Deliveries,
    pub counters: Counters,
    /// What arrived before the counts from before the first pulse, in this order.
    early: Vec<CameraEvent>,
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
    lost: Option<String>,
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
    last_group: Option<HostNanos>,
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

/// When something came that has to come again and again.
#[derive(Clone, Copy, Debug)]
struct Watch {
    pulses: HostNanos,
    report: HostNanos,
    input: HostNanos,
    caught_up: HostNanos,
}

impl Capture {
    pub fn new(id: CaptureId, cameras: &Cameras, settings: &Settings, now: HostNanos) -> Self {
        let recording = &settings.recording;
        Self {
            id,
            phase: Phase::Waiting,
            deliveries: Deliveries::new(cameras),
            counters: Counters::new(cameras),
            early: Vec::new(),
            front_input: FrontInput::new(
                recording.front_gpio_active_edge,
                recording.front_gpio_debounce_ms,
            ),
            watches_input: !recording.front_gpio_enabled,
            ordered: now,
            pulses_before: 0,
            watch: Watch {
                pulses: now,
                report: now,
                input: now,
                caught_up: now,
            },
            is_last_group_known: false,
            lost: None,
            triggers_stopped: None,
            queued: Err("the acquisition did not end as usual".into()),
            resources: None,
        }
    }

    /// Whether pulses come or are about to, and nobody has asked for their end.
    pub fn is_wanted(&self) -> bool {
        matches!(
            self.phase,
            Phase::Starting | Phase::Running | Phase::Restarting
        )
    }

    pub fn has_ended(&self) -> bool {
        self.phase == Phase::Ended
    }

    pub fn is_lost(&self) -> bool {
        self.lost.is_some()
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
        matches!(self.phase, Phase::Running | Phase::Stopping)
    }
}

impl Core {
    pub(super) fn start_capture(&mut self) {
        if self.is_closed {
            self.capture.phase = Phase::Ended;
            return;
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
    pub(super) fn stop_pulses_if_done(&mut self) {
        let is_capturing = self.selector.as_ref().is_some_and(Selector::is_capturing);
        if !self.is_closed || is_capturing {
            return;
        }
        match self.capture.phase {
            Phase::Waiting => self.capture.phase = Phase::Ended,
            Phase::Starting | Phase::Running => {
                self.shorten_pulse();
                self.capture.phase = Phase::Stopping;
                self.order_stop();
            }
            Phase::Stopping | Phase::Restarting | Phase::Ended => {}
        }
    }

    fn order_stop(&mut self) {
        let order = CameraOrder::Stop(StopCapture {
            limit: self.plan.limits.final_counts,
        });
        let effects = &mut self.effects;
        let mut send = || effects.push_back(Effect::Cameras(order));
        match &mut self.selector {
            Some(selector) => selector.stop_generator(self.now, send),
            None => send(),
        }
    }

    pub(super) fn capture_event(&mut self, event: CameraEvent) {
        let is_early = self.selector.is_none()
            && matches!(self.capture.phase, Phase::Starting | Phase::Stopping);
        match event {
            CameraEvent::Started(result) => self.started(result),
            CameraEvent::Stopped(result) => self.stopped(result),
            CameraEvent::AcknowledgementRaised(result) => self.raised(result),
            CameraEvent::AcknowledgementLowered(result) => self.lowered(result),
            CameraEvent::LinkErrors(errors) => self.link_errors(&errors),
            CameraEvent::BoundaryFound { request } => self.boundary_found(request),
            CameraEvent::Input(samples) => self.front_samples(&samples),
            CameraEvent::InputPaused { from, to } => {
                let length = since(HostNanos(from.0), HostNanos(to.0));
                self.input_pauses.count += 1;
                self.input_pauses.longest = self.input_pauses.longest.max(length);
            }
            CameraEvent::InputFailed(error) => self.fail(
                ErrorType::Hardware,
                format!("Front GPI polling failed: {error}"),
            ),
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
            CameraEvent::Group(group) => self.group(&group),
            CameraEvent::Pulses(reading) => self.pulses(&reading),
            CameraEvent::Fault(fault) => self.capture_fault(&fault),
        }
    }

    fn started(&mut self, result: Result<CaptureStart, CameraError>) {
        let start = match result {
            Ok(start) => start,
            Err(error) => {
                self.capture.early.clear();
                // Otherwise the answer to the stop follows.
                if self.capture.phase == Phase::Starting {
                    self.capture.phase = Phase::Ended;
                }
                self.fail(
                    ErrorType::Hardware,
                    format!("The cameras cannot be started: {error}"),
                );
                return;
            }
        };
        if let Err(reason) = self.begin_selection(&start.boundaries) {
            self.capture.early.clear();
            match self.capture.phase {
                // Nothing was accepted, so nothing needs the counts.
                Phase::Stopping => {}
                _ if self.capture.id == CaptureId(1) => {
                    self.capture.phase = Phase::Restarting;
                    self.order_stop();
                    self.notices.push(format!(
                        "The cameras were started a second time, because {reason}."
                    ));
                }
                _ => self.fail(
                    ErrorType::Acquisition,
                    format!("No recording could be proven to be complete, because {reason}."),
                ),
            }
            return;
        }
        if self.capture.phase == Phase::Starting {
            self.capture.phase = Phase::Running;
        }
        self.capture.watch.pulses = self.now;
        self.capture.watch.report = self.now;
        self.capture.watch.input = self.now;
        for event in mem::take(&mut self.capture.early) {
            self.capture_event(event);
        }
    }

    /// Takes the counts from before the first pulse, or says why they are of no use.
    fn begin_selection(&mut self, boundaries: &QuietBoundaries) -> Result<(), String> {
        let (baseline, pulses) = self.quiet_boundary(boundaries)?;
        let settings = self.plan.revision.settings();
        let start = AcquisitionStart {
            capture: self.capture.id,
            window: settings.recording.window,
            frame_rate: self.cameras.rate,
            cameras: self.cameras.timings.clone(),
            baseline,
            baseline_read: self.capture.ordered,
        };
        let mut selector = Selector::new(
            self.cameras.ids.clone(),
            self.capacity().recording_capacity,
            settings.recording.auto_recovery,
            self.now,
            start,
        )
        .map_err(|error| error.to_string())?;
        self.capture.pulses_before = pulses;
        if self.is_closed {
            selector.stop();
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
        capture.counters.first_group_received();
        let is_delivered = |frame: &Frame| matches!(frame, Frame::Delivered(_));
        capture.is_last_group_known = !group.frames.values().all(is_delivered);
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
        self.found(found);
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
            self.capture.watch.pulses = self.now;
            self.found(fault.into_iter().map(Found::applied).collect());
        }
    }

    fn counted(&mut self, report: &CounterReport) {
        let capture = &mut self.capture;
        let findings = capture.counters.observe(&self.cameras, report);
        let faults = findings.faults.into_iter();
        let faults = faults.map(|(fault, since)| {
            Found::from_group(fault, capture.deliveries.groups_before(since))
        });
        let faults = faults.collect();
        if let Some(counted) = capture.counters.counted_until() {
            capture.deliveries.forget_before(counted);
        }
        // A counter that keeps having no value is as bad as no report.
        if capture.counters.unread(&self.cameras).is_none() {
            capture.watch.report = self.now;
        }
        // Alone it proves no loss: the image can have come although the answer did not.
        for index in findings.without_answers {
            self.notices.push(format!(
                "Camera {} did not confirm every Frame Trigger. Check its cable, connector and \
                 port. No image is missing because of this alone.",
                self.cameras.ids[index]
            ));
        }
        self.found(faults);
        self.log(EventBody::IntegrityCounters(findings.event));
        self.log_timing();
    }

    /// The camera process delivers no more groups.
    fn capture_fault(&mut self, fault: &CaptureFault) {
        if mem::replace(&mut self.capture.is_last_group_known, true) {
            // Its fault is known already, but an open window waits for images that nobody
            // sends any more.
            if self.selector.as_ref().is_some_and(Selector::is_capturing)
                && let Some(known) = self.faults.last().cloned()
            {
                let group = self.received_groups().saturating_sub(1);
                self.found(vec![Found::from_group(known, group)]);
            }
            return;
        }
        let images: BTreeMap<_, _> = fault.images().collect();
        let Some(selector) = self.selector.as_mut().filter(|_| !images.is_empty()) else {
            let received = self.received_groups();
            let fault = acquisition_error(fault.error().to_string(), ErrorType::Hardware);
            self.found(vec![Found::from_group(fault, received)]);
            return;
        };
        // No camera had a good image for this group, so it was not sent. But every image
        // counts for the comparison with the pulses.
        let (cameras, id) = (&self.cameras, self.capture.id);
        let deliveries = &mut self.capture.deliveries;
        let group = deliveries.take_failed(cameras, id, &images, self.now);
        if let Ok(observed) = selector.observe(group) {
            self.found(observed.faults.into_iter().map(Found::applied).collect());
        }
    }

    fn received_groups(&self) -> u64 {
        self.selector.as_ref().map_or(0, Selector::received_groups)
    }

    /// Notices that readings are missing although everything that arrived was read.
    pub(super) fn watch_readings(&mut self) {
        let limit = self.plan.limits.counters;
        let watch = &mut self.capture.watch;
        let pause = since(watch.caught_up, self.now);
        watch.caught_up = self.now;
        if pause > AWAY {
            for time in [&mut watch.pulses, &mut watch.report, &mut watch.input] {
                time.0 = (time.0 + pause.as_nanos() as u64).min(self.now.0);
            }
        }
        if self.capture.phase != Phase::Running {
            return;
        }
        let recording = &self.plan.revision.settings().recording;
        if recording.front_gpio_enabled && !self.is_closed && since(watch.input, self.now) > limit {
            // The images are as good as before, so this concerns no recording.
            let limit = limit.as_secs_f64();
            let reason = format!("The front input could not be read for {limit} s.");
            self.fail(ErrorType::Timeout, reason);
            return;
        }
        let watch = &self.capture.watch;
        let (what, first_group) = if since(watch.report, self.now) > limit {
            let unread = self.capture.counters.unread(&self.cameras);
            let what = unread.unwrap_or_else(|| "the counters of the board".into());
            (what, self.capture.counted_groups())
        } else if since(watch.pulses, self.now) > limit {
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
        self.capture.watches_input |= !samples.is_empty();
        self.capture.watch.input = self.now;
        for sample in samples {
            let sample = cam_recorder_requests::InputSample {
                at: MonotonicNanos(sample.at.0),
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
        for (name, id) in self.cameras.names.iter().zip(&self.cameras.ids) {
            let Some(Ok(rises)) = errors.get(name) else {
                continue;
            };
            let count: u64 = rises
                .iter()
                .filter_map(|rise| rise.errors.as_ref().ok())
                .sum();
            if count > 0 {
                self.notices.push(format!(
                    "Camera {id} counted {count} errors on its connection. Check its cable, \
                     connector and port."
                ));
            }
        }
    }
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

fn since(earlier: HostNanos, now: HostNanos) -> Duration {
    Duration::from_nanos(now.0.saturating_sub(earlier.0))
}
