//! Audit retained Rust recorder logs, one or more sessions per trigger matrix.
//!
//! cargo run -p cam-recorder-events --example qualify-triggers -- runtime.jsonl ...
//!
//! No file named inside a log is opened. Use the run report separately to check
//! the files and a scope to measure the actual edges on the acknowledgement pin.

use cam_recorder_events::{
    Acknowledgement, AcknowledgementPhase, AcknowledgementRoute, Capacity, Decision, EventBody,
    EventId, FrontGpio, HostNanos, LifecycleState, LogReader, ReadLimits, Record, RejectionReason,
    Request, RequestGate, RequestRoute, RequestSource, SessionEnd,
};
use serde_json::{Map, Value};
use std::{
    collections::{HashMap, HashSet},
    env,
    fs::File,
    io::{BufRead, BufReader},
    time::Duration,
};

#[derive(Default)]
struct Counts {
    accepted: u64,
    full: u64,
    other_refusals: u64,
    longest_to_high_ns: u64,
    shortest_hold_ns: Option<u64>,
    longest_to_publication_ns: u64,
}

impl Counts {
    fn covered(&self) -> bool {
        self.accepted > 0 && self.full > 0
    }

    fn report(&self, source: &str) {
        println!(
            "{source} accepted={} refused_at_capacity={} other_refusals={}",
            self.accepted, self.full, self.other_refusals
        );
        if let Some(hold) = self.shortest_hold_ns {
            println!(
                "  max_detection_to_high_start_ns={} min_high_end_to_low_start_ns={hold} max_commit_to_writer_complete_ns={}",
                self.longest_to_high_ns, self.longest_to_publication_ns
            );
        }
    }
}

#[derive(Default)]
struct Matrix {
    runs: HashSet<String>,
    keyboard: Counts,
    gpio: Counts,
}

impl Matrix {
    fn add_run(&mut self, id: String) -> Result<(), &'static str> {
        // RunId prints all 16 bytes as lowercase hex. Alternate spellings
        // would otherwise let a single run count twice.
        if id.len() != 32 || !id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err("invalid recorder run ID");
        }
        if !self.runs.insert(id) {
            return Err("duplicate run across logs");
        }
        Ok(())
    }

    fn source(&mut self, source: &RequestSource) -> Result<&mut Counts, &'static str> {
        match source {
            RequestSource::Keyboard => Ok(&mut self.keyboard),
            RequestSource::FrontGpi0 => Ok(&mut self.gpio),
            _ => Err("unknown request source"),
        }
    }
}

struct Pending {
    source: RequestSource,
    detected: HostNanos,
    committed: HostNanos,
    pulse: Duration,
    captured: bool,
    progress: Progress,
}

enum Progress {
    Accepted,
    Issued(HostNanos, HostNanos),
    Completed(HostNanos),
    Writing(HostNanos),
    Published(HostNanos),
}

impl Pending {
    fn acknowledge(
        &mut self,
        ack: Acknowledgement,
        now: HostNanos,
        counts: &mut Counts,
    ) -> Result<(), &'static str> {
        let start = ack.high_started_ns;
        let end = ack.high_completed_ns;
        self.progress = match (&self.progress, ack.phase) {
            (Progress::Accepted, AcknowledgementPhase::CommandIssued)
                if self.committed <= start
                    && start <= end
                    && end <= now
                    && ack.low_started_ns.is_none()
                    && ack.low_completed_ns.is_none() =>
            {
                Progress::Issued(start, end)
            }
            (Progress::Issued(a, b), AcknowledgementPhase::Completed)
                if (*a, *b) == (start, end) =>
            {
                let (Some(low), Some(done)) = (ack.low_started_ns, ack.low_completed_ns) else {
                    return Err("missing low command times");
                };
                if low < end || done < low || done > now {
                    return Err("reversed acknowledgement times");
                }
                let hold = low.0 - end.0;
                if Duration::from_nanos(hold) < self.pulse {
                    return Err("acknowledgement shorter than configured");
                }
                counts.shortest_hold_ns =
                    Some(counts.shortest_hold_ns.map_or(hold, |ns| ns.min(hold)));
                counts.longest_to_high_ns =
                    counts.longest_to_high_ns.max(start.0 - self.detected.0);
                Progress::Completed(now)
            }
            _ => return Err("unexpected acknowledgement phase or high command times"),
        };
        Ok(())
    }
}

#[derive(PartialEq)]
struct Settings {
    limit: u64,
    pulse: Duration,
    timeout: Duration,
    keyboard: Option<String>,
    gpio: Option<&'static str>,
}

impl Settings {
    fn read(config: &Map<String, Value>) -> Option<Self> {
        let recording = config.get("recording")?;
        let limit = recording.get("recording_capacity")?.as_u64()?;
        let ms = recording.get("acknowledgement_pulse_ms")?.as_f64()?;
        let pulse = Duration::try_from_secs_f64(ms / 1000.0).ok()?;
        let timeout_ms = recording.get("boundary_timeout_ms")?.as_f64()?;
        if timeout_ms <= 0.0 {
            return None;
        }
        // Match Core::expire_pending, including its rounding to nanoseconds.
        let timeout = Duration::try_from_secs_f64(timeout_ms / 1000.0).unwrap_or(Duration::MAX);
        let binding = recording.get("keyboard_binding")?.as_str()?;
        let keyboard = recording
            .get("keyboard_enabled")?
            .as_bool()?
            .then(|| binding.to_owned());
        let edge = match recording.get("front_gpio_active_edge")?.as_str()? {
            "rising" => "rising-edge",
            "falling" => "falling-edge",
            _ => return None,
        };
        let gpio = recording
            .get("front_gpio_enabled")?
            .as_bool()?
            .then_some(edge);
        (limit > 0 && ms >= 1.0 && !binding.is_empty()).then_some(Self {
            limit,
            pulse,
            timeout,
            keyboard,
            gpio,
        })
    }

    fn check(
        &self,
        request: &Request,
        start: HostNanos,
        now: HostNanos,
    ) -> Result<(), &'static str> {
        let input = match request.source {
            RequestSource::Keyboard => self.keyboard.as_deref(),
            RequestSource::FrontGpi0 => self.gpio,
            _ => None,
        };
        if input != Some(request.configured_input.as_str()) {
            return Err("request does not match an enabled input");
        }
        let decision = request.decision_timestamp_ns;
        if request.detected_ns < start || request.detected_ns > decision || decision > now {
            return Err("decision outside request interval");
        }
        match request.decision {
            // The request is accepted at commitment, after admission. A
            // refusal can wait in a queue but is logged at its decision.
            Decision::Accepted { .. }
                if Duration::from_nanos(now.0 - decision.0) > self.timeout =>
            {
                Err("boundary committed after the configured timeout")
            }
            Decision::Rejected { .. } if decision != now => {
                Err("refusal time differs from decision")
            }
            _ => Ok(()),
        }
    }
}

#[derive(Default)]
struct Acquisition {
    board_model: Option<String>,
    shutdown_requested: bool,
    gpio: Option<FrontGpio>,
    started: bool,
    route: Option<AcknowledgementRoute>,
    armed: Option<HostNanos>,
}

impl Acquisition {
    fn check_acceptance(
        &self,
        request: &Request,
        low_since: Option<HostNanos>,
    ) -> Result<(), &'static str> {
        if self.shutdown_requested {
            return Err("accepted request after shutdown was requested");
        }
        // Core::commit can already have announced capturing_post. Use the
        // first arming of this acquisition, not the last lifecycle state.
        if self.armed.is_none_or(|armed| request.detected_ns < armed) {
            return Err("accepted request detected before arming");
        }
        // A queued detection can predate the previous low report. The
        // selector must have processed it before admitting the next request.
        if low_since.is_none_or(|low| request.decision_timestamp_ns < low) {
            return Err("request admitted before the previous acknowledgement ended");
        }
        if let RequestRoute::Changed(route) = &request.route
            && route != &self.route
        {
            return Err("unconfirmed acknowledgement route");
        }
        Ok(())
    }
}

fn outstanding(reported: u64, pending: usize) -> Result<(), &'static str> {
    if reported != pending as u64 {
        return Err("slot counts disagree with acceptances and releases");
    }
    Ok(())
}

fn occupancy(capacity: Capacity, limit: u64, pending: usize) -> Result<(), &'static str> {
    if capacity.recording_capacity.get() != limit || capacity.outstanding_segments > limit {
        return Err("slot counts disagree with recording capacity");
    }
    outstanding(capacity.outstanding_segments, pending)
}

// The recorder logs writer-start before dispatch and writer-complete after the
// answer. Writing, any rewrites and the final sync fit inside those events.
// Queueing and waiting for clearance can make the interval longer. Round its
// upper bound through the same floating-point seconds as the event format.
fn work_fits(start: HostNanos, end: HostNanos, work: Duration) -> bool {
    let Some(elapsed) = end.0.checked_sub(start.0) else {
        return false;
    };
    let seconds = Duration::from_nanos(elapsed).as_secs_f64();
    work <= Duration::from_secs_f64(seconds)
}

// LogReader proves the session order, identity of each segment, single successful
// ACK pair, capture, validity and shutdown. Also check the command timestamps and
// slot releases, which are informational for the normal session verdict.
fn audit(input: impl BufRead, totals: &mut Matrix) -> Result<(), &'static str> {
    // Bound the extra index even if a damaged log never releases any slots.
    let limits = ReadLimits {
        total_bytes: 256 * 1024 * 1024,
        ..ReadLimits::default()
    };
    let mut log = LogReader::with_limits(input, limits);
    let mut pending = HashMap::<EventId, Pending>::new();
    // A refusal can belong to an older revision.
    let mut revisions = HashMap::<u64, Settings>::new();
    let mut start = None;
    let mut acquisition_index = None;
    let mut tuning_restart = None;
    let mut acquisition = Acquisition::default();
    let mut last_commit = HostNanos(0);
    let mut last_event = HostNanos(0);
    // The acknowledgement output is shared even when several writers are busy.
    let mut low_since = Some(HostNanos(0));
    for entry in log.by_ref() {
        let event = entry
            .content
            .ok()
            .and_then(Record::into_event)
            .ok_or("damaged, unsupported or oversized log")?;
        let now = event.monotonic_ns;
        // Core::advance keeps the session clock monotonic. The recorder stamps
        // shutdown-complete on the same clock after draining the writers.
        if event.body.segment().is_some()
            || matches!(
                &event.body,
                EventBody::SessionStart(_)
                    | EventBody::ShutdownRequested(_)
                    | EventBody::AcquisitionStopped(_)
                    | EventBody::PublicationMonitor(_)
                    | EventBody::ShutdownComplete(_)
                    | EventBody::RecoveryStarted(_)
                    | EventBody::RecoveryAcquisitionStopped(_)
                    | EventBody::RecoveryRestarting(_)
                    | EventBody::RecoveryRetry(_)
                    | EventBody::RecoveryHistoryReady(_)
                    | EventBody::RecoveryComplete(_)
                    | EventBody::TuningUnlocked(_)
                    | EventBody::TuningLocked(_)
                    | EventBody::TuningRestarting(_)
                    | EventBody::TuningRoiContext(_)
                    | EventBody::FrontGpioStartup(_)
                    | EventBody::Startup(_)
                    | EventBody::AcknowledgementStartup(_)
                    | EventBody::HardwareConfiguration(_)
                    | EventBody::TriggerEligibility(_)
                    | EventBody::Lifecycle(_)
                    | EventBody::ConfigurationApplied(_)
                    | EventBody::Request(_)
            )
        {
            if now < last_event {
                return Err("session event time went backwards");
            }
            last_event = now;
        }
        // Recovery and Lock both restart the cameras without changing the
        // revision. LogReader checks the acquisition index on every line.
        if acquisition_index != Some(event.acquisition_index) {
            acquisition_index = Some(event.acquisition_index);
            acquisition = Acquisition::default();
        }
        let revision = event.configuration_revision;
        match event.body {
            EventBody::SessionStart(_) => start = Some(now),
            // Stop admitting new requests, but allow accepted work to drain.
            EventBody::ShutdownRequested(_) => acquisition.shutdown_requested = true,
            EventBody::PublicationMonitor(monitor) => {
                outstanding(monitor.outstanding_segments, pending.len())?;
            }
            EventBody::TuningRestarting(restart) => {
                tuning_restart = Some(restart.next_acquisition_index);
            }
            // In an explicit full-sensor preview the context replaces Startup.
            // LogReader validates the temporary settings and keeps recording
            // disarmed. Still check this acquisition's own GPIO and route.
            EventBody::TuningRoiContext(_) if tuning_restart == acquisition_index => {
                acquisition.started = true;
            }
            // Failed opens can report GPIO and retry under the same index.
            EventBody::RecoveryRetry(_) => acquisition = Acquisition::default(),
            // A writer can release a slot between any two stop or recovery reports.
            EventBody::RecoveryHistoryReady(ready) => {
                outstanding(ready.outstanding_segments, pending.len())?;
            }
            EventBody::RecoveryComplete(complete) => {
                outstanding(complete.outstanding_segments, pending.len())?;
            }
            EventBody::AcquisitionStopped(stopped) => {
                if low_since.is_none() {
                    return Err("acquisition stopped without a confirmed low");
                }
                outstanding(stopped.outstanding_segments, pending.len())?;
            }
            EventBody::RecoveryAcquisitionStopped(stopped) => {
                outstanding(stopped.outstanding_segments, pending.len())?;
            }
            EventBody::FrontGpioStartup(gpio) => {
                if gpio.signal_mode != "single-ended"
                    || gpio.input_bias != "pull-up"
                    || gpio.output_inversion != "not-inverted"
                    || !gpio.front_gpi1_high
                    || gpio.front_gpo1_source != "GND"
                {
                    return Err("unexpected front GPIO readback");
                }
                acquisition.gpio = Some(gpio);
            }
            EventBody::Startup(startup) => {
                if acquisition.gpio.is_none() {
                    return Err("startup without front GPIO readback");
                }
                acquisition.started = true;
                // LogReader requires the same identity on every later startup.
                if revisions.is_empty() {
                    totals.add_run(startup.run_id)?;
                }
                let settings = Settings::read(&startup.resolved_configuration)
                    .ok_or("missing or invalid recording settings")?;
                if settings.keyboard != startup.keyboard_binding
                    || settings.gpio.is_some() != startup.front_gpio_enabled
                    || revisions
                        .get(&revision)
                        .is_some_and(|before| *before != settings)
                {
                    return Err("startup disagrees with applied settings");
                }
                occupancy(startup.capacity, settings.limit, pending.len())?;
                revisions.insert(revision, settings);
            }
            EventBody::HardwareConfiguration(configuration) => {
                acquisition.board_model = configuration
                    .board
                    .get("model")
                    .and_then(Value::as_str)
                    .filter(|model| !model.trim().is_empty())
                    .map(str::to_owned);
            }
            EventBody::AcknowledgementStartup(route) => {
                if !acquisition.started
                    || !route.validated
                    || acquisition.board_model.as_ref() != Some(&route.details.adapter)
                    || acquisition.gpio.as_ref() != Some(&route.details.gpio)
                {
                    return Err("unsound acknowledgement route");
                }
                acquisition.route = Some(route);
            }
            EventBody::Lifecycle(event) if event.state == LifecycleState::Armed => {
                if acquisition.route.is_none() || event.request_gate != Some(RequestGate::Open) {
                    return Err("arming without an open gate and confirmed route");
                }
                acquisition.armed.get_or_insert(now);
            }
            EventBody::ConfigurationApplied(change) => {
                let settings = Settings::read(&change.resolved_configuration)
                    .ok_or("missing or invalid recording settings")?;
                revisions.insert(revision, settings);
            }
            EventBody::Request(request) => {
                let settings = revisions.get(&revision).ok_or("request without settings")?;
                settings.check(&request, start.ok_or("request before session start")?, now)?;
                if matches!(request.decision, Decision::Accepted { .. }) {
                    acquisition.check_acceptance(&request, low_since.take())?;
                }
                let limit = settings.limit;
                let counts = totals.source(&request.source)?;
                match request.decision {
                    Decision::Accepted {
                        segment,
                        boundary_committed_ns: committed,
                    } => {
                        // Core::commit uses the same clock reading for the boundary and
                        // acceptance, then queues the command that raises the output.
                        if committed != now {
                            return Err("acceptance time differs from the boundary commitment");
                        }
                        last_commit = committed;
                        counts.accepted += 1;
                        pending.insert(
                            segment.event_id,
                            Pending {
                                source: request.source,
                                detected: request.detected_ns,
                                committed,
                                pulse: settings.pulse,
                                captured: false,
                                progress: Progress::Accepted,
                            },
                        );
                    }
                    Decision::Rejected {
                        reason: RejectionReason::WriterBusy,
                        ..
                    } => {
                        if pending.len() as u64 != limit
                            || request.decision_timestamp_ns < last_commit
                        {
                            return Err("writer busy without full capacity");
                        }
                        counts.full += 1;
                    }
                    Decision::Rejected { .. } => counts.other_refusals += 1,
                }
                occupancy(request.capacity, limit, pending.len())?;
            }
            EventBody::Acknowledgement(ack) => {
                let segment = pending
                    .get_mut(&ack.segment.event_id)
                    .ok_or("orphan acknowledgement")?;
                segment.acknowledge(ack, now, totals.source(&segment.source)?)?;
                if let Progress::Completed(done) = segment.progress {
                    low_since = Some(done);
                }
            }
            EventBody::CaptureComplete(capture) => {
                if capture.last_received_ns.is_some_and(|time| time > now) {
                    return Err("capture completed before the last image arrived");
                }
                let segment = pending
                    .get_mut(&capture.segment.event_id)
                    .ok_or("orphan capture")?;
                segment.captured = true;
            }
            EventBody::WriterStart(writer) => {
                outstanding(writer.outstanding_segments, pending.len())?;
                let segment = pending
                    .get_mut(&writer.segment.event_id)
                    .ok_or("orphan writer start")?;
                if !segment.captured || !matches!(segment.progress, Progress::Completed(_)) {
                    return Err("writing before completed capture and acknowledgement");
                }
                segment.progress = Progress::Writing(now);
            }
            EventBody::WriterComplete(writer) => {
                let segment = pending
                    .get_mut(&writer.segment.event_id)
                    .ok_or("orphan publication")?;
                let Progress::Writing(started) = segment.progress else {
                    return Err("publication without writer start");
                };
                if !work_fits(started, now, writer.write_duration_seconds) {
                    return Err("writer duration exceeds the publication interval");
                }
                let counts = totals.source(&segment.source)?;
                counts.longest_to_publication_ns = counts
                    .longest_to_publication_ns
                    .max(now.0 - segment.committed.0);
                segment.progress = Progress::Published(now);
            }
            EventBody::CapacityReleased(release) => {
                let segment = pending
                    .remove(&release.segment.event_id)
                    .ok_or("orphan release")?;
                if !matches!(segment.progress, Progress::Published(time) if time <= now) {
                    return Err("release before publication");
                }
                let settings = revisions.get(&revision).ok_or("release without settings")?;
                occupancy(release.capacity, settings.limit, pending.len())?;
            }
            _ => {}
        }
    }
    let SessionEnd::Stopped(summary) = log.session_end() else {
        return Err("incomplete or contradictory log");
    };
    if log.reported_trouble().is_some() || summary.saved_valid != summary.accepted() {
        return Err("session failure or recording without a valid result");
    }
    if !pending.is_empty() {
        return Err("missing slot release");
    }
    Ok(())
}

fn main() -> Result<(), String> {
    let paths = env::args_os().skip(1);
    if paths.len() == 0 {
        return Err("usage: qualify-triggers runtime.jsonl ...".into());
    }
    let mut totals = Matrix::default();
    for (index, path) in paths.enumerate() {
        let input = File::open(path)
            .map_err(|e| format!("cannot open log {} ({})", index + 1, e.kind()))?;
        audit(BufReader::new(input), &mut totals)
            .map_err(|why| format!("log {} — {why}", index + 1))?;
    }
    println!("Log evidence only. Files and electrical edges were not measured.");
    println!(
        "List (2.3 s), launch to Armed (5.3 s) and shutdown to exit (0.58 s) need external timing."
    );
    totals.keyboard.report("keyboard");
    totals.gpio.report("front-gpi0");
    if !totals.keyboard.covered() || !totals.gpio.covered() {
        return Err("each source needs acceptance and refusal at full capacity".into());
    }
    Ok(())
}

#[cfg(test)]
#[path = "../tests/common/mod.rs"]
mod common;

#[cfg(test)]
mod tests {
    use super::*;
    use common::Recorder;
    use serde_json::json;

    const ARMED: u64 = 900_000_000;
    const COMMIT: u64 = 1_000_000_000;
    const HIGH: u64 = COMMIT + 200;
    const HIGH_DONE: u64 = HIGH + 100;
    const LOW: u64 = HIGH_DONE + 1_250_000;
    const LOW_DONE: u64 = LOW + 100;
    // 150 post-trigger frames at 100 Hz, then 900 ms to publish.
    const WRITE: u64 = COMMIT + 1_500_000_000;
    const REFUSAL: u64 = WRITE + 10_000_000;
    const STORED: u64 = WRITE + 900_000_000;

    fn trial(source: &str, valid: bool) -> Recorder {
        trial_after(source, valid, |_| {})
    }

    fn trial_after(source: &str, valid: bool, prepare: impl FnOnce(&mut Recorder)) -> Recorder {
        let (run, input) = match source {
            "keyboard" => (1, "Ctrl+R"),
            "front-gpi0" => (2, "rising-edge"),
            _ => unreachable!(),
        };
        let mut recorder = Recorder::of_run(run);
        recorder.open();
        prepare(&mut recorder);
        let mut capturing = recorder.last("lifecycle");
        capturing["state"] = json!("capturing_post");
        capturing.as_object_mut().unwrap().remove("request_gate");
        recorder.events.push(capturing);
        recorder.accept();
        recorder.capture(valid);
        recorder.reject();
        recorder.finish(None);
        let mut recorder = recorder.stop();
        recorder.move_before("acknowledgement", "capture-complete");
        recorder.move_before("frame-loss", "writer-complete");
        for event in &mut recorder.events {
            if event.get("recording_capacity").is_some() {
                event["recording_capacity"] = json!(1);
            }
            if event["event"] == "front-gpio-startup" {
                event["front_gpo1_source"] = json!("GND");
            }
            if event["event"] == "acknowledgement-startup" {
                event["details"]["adapter"] = json!("syn-board");
                event["details"]["front_gpo1_source"] = json!("GND");
            }
            if event["event"] == "startup" {
                let recording = &mut event["resolved_configuration"]["recording"];
                recording["recording_capacity"] = json!(1);
                recording["acknowledgement_pulse_ms"] = json!(1.25);
                recording["boundary_timeout_ms"] = json!(1000.0);
                recording["keyboard_enabled"] = json!(true);
                recording["keyboard_binding"] = json!("Ctrl+R");
                recording["front_gpio_enabled"] = json!(true);
                recording["front_gpio_active_edge"] = json!("rising");
            }
            if event["event"] == "request" {
                event["source"] = json!(source);
                event["configured_input"] = json!(input);
                if event["decision"] == "accepted" {
                    event["detected_ns"] = json!(COMMIT - 200);
                    event["decision_timestamp_ns"] = json!(COMMIT - 100);
                    event["boundary_committed_ns"] = json!(COMMIT);
                } else {
                    event["detected_ns"] = json!(REFUSAL - 100);
                    event["decision_timestamp_ns"] = json!(REFUSAL);
                    event["decision"] = json!("writer_busy");
                    event["rejection_reason"] = json!("writer_busy");
                }
            }
            if event["event"] == "acknowledgement" {
                event["high_started_ns"] = json!(HIGH);
                event["high_completed_ns"] = json!(HIGH_DONE);
                if event["phase"] == "completed" {
                    event["low_started_ns"] = json!(LOW);
                    event["low_completed_ns"] = json!(LOW_DONE);
                }
            }
            let time = match event["event"].as_str().unwrap() {
                "lifecycle" if event["state"] == "armed" => ARMED,
                "trigger-eligibility" => ARMED,
                "lifecycle" if event["state"] == "capturing_post" => COMMIT,
                "request" if event["decision"] == "accepted" => COMMIT,
                "request" => REFUSAL,
                "acknowledgement" if event["phase"] == "command-issued" => HIGH_DONE,
                "acknowledgement" => LOW_DONE,
                "capture-complete" | "writer-start" => WRITE,
                "frame-loss" | "writer-complete" | "capacity-released" => STORED,
                "lifecycle" if event["state"] == "frame-triggers-stopped" => STORED + 1_000_000,
                "shutdown-requested"
                | "acquisition-stopped"
                | "publication-monitor"
                | "shutdown-complete" => STORED + 1_000_000,
                _ => continue,
            };
            event["monotonic_ns"] = json!(time);
        }
        recorder
    }

    #[test]
    fn coverage_and_timings_can_come_from_separate_sessions() {
        let mut totals = Matrix::default();
        for source in ["keyboard", "front-gpi0"] {
            let session = trial(source, true);
            audit(session.log().as_bytes(), &mut totals).unwrap();
            let counts = totals
                .source(&RequestSource::from(source.to_owned()))
                .unwrap();
            assert!(counts.covered());
            assert_eq!((counts.accepted, counts.full), (1, 1));
            assert_eq!(counts.longest_to_high_ns, 400);
            assert_eq!(counts.shortest_hold_ns, Some(1_250_000));
            assert_eq!(counts.longest_to_publication_ns, STORED - COMMIT);
        }
        assert!(totals.keyboard.covered() && totals.gpio.covered());
    }

    #[test]
    fn a_different_refusal_at_full_capacity_does_not_count() {
        let mut session = trial("keyboard", true);
        let refused = session.place("request");
        session.events[refused]["decision"] = json!("capturing_post");
        session.events[refused]["rejection_reason"] = json!("capturing_post");
        let mut totals = Matrix::default();
        audit(session.log().as_bytes(), &mut totals).unwrap();
        assert_eq!(totals.keyboard.other_refusals, 1);
        assert!(!totals.keyboard.covered());
    }

    fn fails(session: &Recorder) {
        assert!(audit(session.log().as_bytes(), &mut Matrix::default()).is_err());
    }

    #[test]
    fn one_run_cannot_supply_two_contradictory_logs() {
        let mut totals = Matrix::default();
        let keyboard = trial("keyboard", true);
        audit(keyboard.log().as_bytes(), &mut totals).unwrap();
        let mut gpio = trial("front-gpi0", true);
        let startup = gpio.place("startup");
        gpio.events[startup]["run_id"] = keyboard.last("startup")["run_id"].clone();
        assert_eq!(
            audit(gpio.log().as_bytes(), &mut totals),
            Err("duplicate run across logs")
        );
    }

    #[test]
    fn only_canonical_recorder_run_ids_can_contribute_evidence() {
        let mut totals = Matrix::default();
        let mut keyboard = trial("keyboard", true);
        let startup = keyboard.place("startup");
        keyboard.events[startup]["run_id"] = json!(format!("{:032x}", 10));
        audit(keyboard.log().as_bytes(), &mut totals).unwrap();

        let mut gpio = trial("front-gpi0", true);
        let startup = gpio.place("startup");
        for id in [
            format!("{:032X}", 10),
            format!("{:031x}", 10),
            format!("{:033x}", 10),
            format!("{:031x}g", 0),
        ] {
            gpio.events[startup]["run_id"] = json!(id);
            assert_eq!(
                audit(gpio.log().as_bytes(), &mut totals),
                Err("invalid recorder run ID")
            );
        }
        assert_eq!(totals.gpio.accepted, 0);
    }

    #[test]
    fn both_decisions_must_use_the_enabled_input() {
        for (source, wrong) in [("keyboard", "rising-edge"), ("front-gpi0", "Ctrl+R")] {
            for accepted in [true, false] {
                let mut session = trial(source, true);
                let request = session
                    .events
                    .iter_mut()
                    .find(|e| e["event"] == "request" && (e["decision"] == "accepted") == accepted)
                    .unwrap();
                request["configured_input"] = json!(wrong);
                fails(&session);
            }
        }
        let mut session = trial("front-gpi0", true);
        let startup = session.place("startup");
        session.events[startup]["front_gpio_enabled"] = json!(false);
        fails(&session);
        session.events[startup]["resolved_configuration"]["recording"]["front_gpio_enabled"] =
            json!(false);
        fails(&session);
        let mut session = trial("keyboard", true);
        let startup = session.place("startup");
        session.events[startup]["keyboard_binding"] = Value::Null;
        fails(&session);
        session.events[startup]["resolved_configuration"]["recording"]["keyboard_enabled"] =
            json!(false);
        fails(&session);
    }

    #[test]
    fn an_accepted_request_needs_the_announced_route() {
        let mut session = trial("keyboard", true);
        let request = session
            .events
            .iter_mut()
            .find(|e| e["decision"] == "accepted")
            .unwrap();
        request["acknowledgement_route_startup"] = Value::Null;
        fails(&session);
        let mut session = trial("keyboard", true);
        let announcement = session.place("acknowledgement-startup");
        session.events.remove(announcement);
        fails(&session);
    }

    #[test]
    fn a_shutdown_closes_admission_before_the_cameras_stop() {
        let mut session = trial("keyboard", true);
        let mut shutdown = session.events.remove(session.place("shutdown-requested"));
        shutdown["monotonic_ns"] = json!(ARMED + 1);
        let after_arming = session.place("trigger-eligibility") + 1;
        session.events.insert(after_arming, shutdown);
        fails(&session);
    }

    #[test]
    fn each_acknowledgement_route_must_name_the_board_that_opened() {
        let mut session = trial_after_lock();
        let startup = session.place("acknowledgement-startup");
        session.events[startup]["details"]["adapter"] = json!("another-board");
        fails(&session);

        let mut session = trial_after_lock();
        session
            .events
            .remove(session.place("hardware-configuration"));
        fails(&session);
    }

    #[test]
    fn a_publication_monitor_must_account_for_released_slots() {
        let mut session = trial("keyboard", true);
        let at = session.place("publication-monitor");
        session.events[at]["outstanding_segments"] = json!(1);
        fails(&session);
    }

    #[test]
    fn eligibility_cannot_postdate_the_next_acceptance() {
        let mut session = trial("keyboard", true);
        let at = session.place("trigger-eligibility");
        session.events[at]["monotonic_ns"] = json!(COMMIT + 1);
        fails(&session);
    }

    #[test]
    fn both_gpio_readbacks_must_match_the_recorder() {
        let mut missing = trial("keyboard", true);
        let gpio = missing.place("front-gpio-startup");
        missing.events.remove(gpio);
        fails(&missing);

        for (field, wrong) in [
            ("front_gpi1_high", json!(false)),
            ("signal_mode", json!("differential")),
            ("input_bias", json!("pull-down")),
            ("output_inversion", json!("inverted")),
            ("front_gpo1_source", json!("NotBypassFrontGPI1")),
        ] {
            let mut session = trial("front-gpi0", true);
            let gpio = session.place("front-gpio-startup");
            let route = session.place("acknowledgement-startup");
            session.events[route]["details"][field] = wrong.clone();
            fails(&session);
            // Even two matching reports cannot certify the wrong wiring.
            session.events[gpio][field] = wrong;
            fails(&session);
        }
        let mut unvalidated = trial("keyboard", true);
        let route = unvalidated.place("acknowledgement-startup");
        unvalidated.events[route]["validated"] = json!(false);
        fails(&unvalidated);
    }

    fn armed(session: &Recorder) -> usize {
        session
            .events
            .iter()
            .position(|event| event["state"] == "armed")
            .unwrap()
    }

    #[test]
    fn startup_and_initial_arming_must_precede_acceptance() {
        for name in ["front-gpio-startup", "startup", "acknowledgement-startup"] {
            let mut session = trial("keyboard", true);
            let index = session.place(name);
            session.events[index]["monotonic_ns"] = json!(ARMED + 1);
            fails(&session);
        }
        let mut session = trial("keyboard", true);
        let index = armed(&session);
        session.events[index]["monotonic_ns"] = json!(COMMIT + 1);
        fails(&session);
        session.events.remove(index);
        fails(&session);
    }

    // Only the final acquisition arms at ARMED.
    fn time_through(session: &mut Recorder, name: &str) {
        let end = session.place(name);
        for (i, event) in session.events[..=end].iter_mut().enumerate() {
            event["monotonic_ns"] = json!((i + 1) * 10_000_000);
        }
    }

    #[test]
    fn a_recovery_retry_discards_the_failed_attempts_gpio_readback() {
        let mut session = trial_after("front-gpi0", true, Recorder::recover);
        let retry = session.place("recovery-retry");
        // Both attempts report the same acquisition index.
        let failed_open = session.last("front-gpio-startup");
        session.events.insert(retry, failed_open);
        time_through(&mut session, "recovery-complete");
        audit(session.log().as_bytes(), &mut Matrix::default()).unwrap();

        let retry = session.place("recovery-retry");
        let timestamp = session.events[retry]["monotonic_ns"].clone();
        session.events[retry]["monotonic_ns"] = session.events[retry - 2]["monotonic_ns"].clone();
        assert_eq!(
            audit(session.log().as_bytes(), &mut Matrix::default()),
            Err("session event time went backwards")
        );

        session.events[retry]["monotonic_ns"] = timestamp;
        session.events.remove(session.place("front-gpio-startup"));
        assert_eq!(
            audit(session.log().as_bytes(), &mut Matrix::default()),
            Err("startup without front GPIO readback")
        );
    }

    #[test]
    fn a_temporary_sensor_preview_keeps_the_earlier_trigger_evidence() {
        let mut run = trial("keyboard", true);
        let after_release = run.place("shutdown-requested");
        run.events.truncate(after_release);
        run.emit("tuning-unlocked", json!({"explicit_restarts": true}));
        run.close(false);
        run.emit("tuning-restarting", json!({"next_acquisition_index": 2}));
        run.acquisition = 2;
        run.emit("front-gpio-startup", json!({"front_gpo1_source": "GND"}));
        let mut temporary = run.last("startup")["resolved_configuration"].clone();
        temporary["hardware"] = json!({"frame_rate_hz": 25.0});
        temporary["camera1"]["roi"] = json!([0, 0, 1920, 1080]);
        run.emit(
            "tuning-roi-context",
            json!({"camera_id": "SYN-LEFT", "temporary_configuration": temporary}),
        );
        run.emit("hardware-configuration", json!({}));
        let details = run.last("acknowledgement-startup")["details"].clone();
        run.emit("acknowledgement-startup", json!({"details": details}));
        let mut run = run.stop();
        for (i, event) in run.events[after_release..].iter_mut().enumerate() {
            event["monotonic_ns"] = json!(STORED + i as u64 + 1);
        }

        let mut totals = Matrix::default();
        audit(run.log().as_bytes(), &mut totals).unwrap();
        assert!(totals.keyboard.covered());

        let route = run.place("acknowledgement-startup");
        run.events[route]["details"]["front_gpi1_high"] = json!(false);
        assert_eq!(
            audit(run.log().as_bytes(), &mut Matrix::default()),
            Err("unsound acknowledgement route")
        );
        run.events[route]["details"]["front_gpi1_high"] = json!(true);
        run.events.remove(run.place("front-gpio-startup"));
        fails(&run);
    }

    fn trial_after_lock() -> Recorder {
        let mut session = trial_after("keyboard", true, |run| {
            run.emit("tuning-unlocked", json!({"explicit_restarts": true}));
            run.close(false);
            run.events.last_mut().unwrap()["outstanding_segments"] = json!(0);
            run.emit("tuning-restarting", json!({"next_acquisition_index": 2}));
            run.acquisition = 2;
            run.emit("front-gpio-startup", json!({}));
            run.emit_startup();
            run.emit("hardware-configuration", json!({}));
            run.emit("acknowledgement-startup", json!({}));
            run.emit("tuning-locked", run.history());
            run.emit("lifecycle", json!({"state": "armed"}));
        });
        time_through(&mut session, "tuning-locked");
        session
    }

    #[test]
    fn tuning_gate_changes_cannot_postdate_the_next_acceptance() {
        for event in ["tuning-locked", "tuning-unlocked"] {
            let mut session = trial_after_lock();
            let at = session.place(event);
            session.events[at]["monotonic_ns"] = json!(COMMIT + 1);
            assert_eq!(
                audit(session.log().as_bytes(), &mut Matrix::default()),
                Err("session event time went backwards"),
                "{event}"
            );
        }
    }

    #[test]
    fn lock_requires_fresh_gpio_and_arming_on_the_same_revision() {
        let mut session = trial_after_lock();
        let accepted = session
            .events
            .iter()
            .position(|event| event["decision"] == "accepted")
            .unwrap();
        session.events[accepted]["detected_ns"] = json!(ARMED);
        audit(session.log().as_bytes(), &mut Matrix::default()).unwrap();
        session.events[accepted]["detected_ns"] = json!(ARMED - 1);
        assert_eq!(
            audit(session.log().as_bytes(), &mut Matrix::default()),
            Err("accepted request detected before arming")
        );
        session.events[accepted]["detected_ns"] = json!(ARMED);
        session.events.remove(session.place("front-gpio-startup"));
        assert_eq!(
            audit(session.log().as_bytes(), &mut Matrix::default()),
            Err("startup without front GPIO readback")
        );
    }

    #[test]
    fn only_accepted_inputs_have_to_be_detected_after_arming() {
        for decision in [ARMED - 1, COMMIT - 100] {
            let mut session = trial("keyboard", true);
            let request = session
                .events
                .iter_mut()
                .find(|e| e["decision"] == "accepted")
                .unwrap();
            request["detected_ns"] = json!(ARMED - 2);
            request["decision_timestamp_ns"] = json!(decision);
            fails(&session);
        }
        // A queued refusal can describe input from before arming, but not
        // before this session began. Its timestamp is the decision itself.
        let mut session = trial("keyboard", true);
        let start = session.last("session-start")["monotonic_ns"]
            .as_u64()
            .unwrap();
        let refused = session.place("request");
        session.events[refused]["detected_ns"] = json!(start);
        audit(session.log().as_bytes(), &mut Matrix::default()).unwrap();
        session.events[refused]["detected_ns"] = json!(start - 1);
        fails(&session);
        session.events[refused]["detected_ns"] = json!(start);
        session.events[refused]["decision_timestamp_ns"] = json!(REFUSAL - 1);
        fails(&session);
    }

    #[test]
    fn the_boundary_deadline_includes_the_last_rounded_nanosecond() {
        let mut session = trial("keyboard", true);
        let startup = session.place("startup");
        let set_limit = |session: &mut Recorder, ms: Value| {
            session.events[startup]["resolved_configuration"]["recording"]["boundary_timeout_ms"] =
                ms;
        };
        // The fixture waits 100 ns from admission to commitment.
        set_limit(&mut session, json!(0.000_099_6));
        audit(session.log().as_bytes(), &mut Matrix::default()).unwrap();
        set_limit(&mut session, json!(0.000_099_4));
        fails(&session);
        set_limit(&mut session, Value::Null);
        fails(&session);
    }

    #[test]
    fn acceptance_and_boundary_are_the_same_instant() {
        for when in [COMMIT - 1, COMMIT + 1, HIGH + 1] {
            let mut session = trial("keyboard", true);
            let accepted = session
                .events
                .iter_mut()
                .find(|e| e["decision"] == "accepted")
                .unwrap();
            accepted["monotonic_ns"] = json!(when);
            fails(&session);
        }
    }

    #[test]
    fn writer_work_must_fit_between_dispatch_and_publication() {
        let mut session = trial("keyboard", true);
        let publication = session.place("writer-complete");
        session.events[publication]["write_duration_seconds"] = json!(0.9);
        audit(session.log().as_bytes(), &mut Matrix::default()).unwrap();
        session.events[publication]["write_duration_seconds"] = json!(0.900_000_001);
        fails(&session);

        let mut session = trial("keyboard", true);
        let start = session.place("writer-start");
        session.events[start]["monotonic_ns"] = json!(LOW_DONE - 1);
        fails(&session);
        let mut session = trial("keyboard", true);
        session.move_before("writer-start", "capture-complete");
        fails(&session);
    }

    #[test]
    fn duration_rounding_can_cross_the_integer_nanosecond_limit() {
        // At this magnitude the nearest floating-point duration is longer.
        let elapsed = Duration::new(1 << 24, 2);
        let logged = Duration::from_secs_f64(elapsed.as_secs_f64());
        assert!(logged > elapsed);
        let end = HostNanos(elapsed.as_nanos() as u64);
        assert!(work_fits(HostNanos(0), end, logged));
        assert!(!work_fits(end, HostNanos(0), Duration::ZERO));
    }

    #[test]
    fn command_completion_cannot_follow_its_log_event() {
        for (phase, early) in [
            ("command-issued", HIGH_DONE - 1),
            ("completed", LOW_DONE - 1),
        ] {
            let mut session = trial("keyboard", true);
            let ack = session
                .events
                .iter_mut()
                .find(|e| e["event"] == "acknowledgement" && e["phase"] == phase)
                .unwrap();
            ack["monotonic_ns"] = json!(early);
            fails(&session);
        }
    }

    #[test]
    fn only_detection_can_precede_the_previous_low_report() {
        let session = trial("keyboard", true);
        let mut request = common::events(&session.log())
            .into_iter()
            .find_map(|event| match event.body {
                EventBody::Request(request) => Some(request),
                _ => None,
            })
            .unwrap();
        let acquisition = Acquisition {
            armed: Some(HostNanos(ARMED)),
            ..Acquisition::default()
        };
        let report = Some(request.decision_timestamp_ns);
        assert!(request.detected_ns < request.decision_timestamp_ns);
        acquisition.check_acceptance(&request, report).unwrap();
        assert!(acquisition.check_acceptance(&request, None).is_err());
        request.decision_timestamp_ns.0 -= 1;
        assert!(acquisition.check_acceptance(&request, report).is_err());
    }

    #[test]
    fn the_decision_requires_a_full_slot_even_if_detection_was_earlier() {
        let mut session = trial("keyboard", true);
        let refused = session.place("request");
        session.events[refused]["detected_ns"] = json!(COMMIT - 200);
        audit(session.log().as_bytes(), &mut Matrix::default()).unwrap();
        session.events[refused]["decision_timestamp_ns"] = json!(COMMIT - 1);
        fails(&session);
    }

    #[test]
    fn capture_cannot_finish_before_the_last_image_arrives() {
        let mut session = trial("keyboard", true);
        let at = session.place("capture-complete");
        // Older recordings omit the receipt time.
        assert!(session.events[at].get("last_received_ns").is_none());
        audit(session.log().as_bytes(), &mut Matrix::default()).unwrap();
        session.events[at]["last_received_ns"] = json!(WRITE);
        audit(session.log().as_bytes(), &mut Matrix::default()).unwrap();
        session.events[at]["last_received_ns"] = json!(WRITE + 1);
        fails(&session);
    }

    #[test]
    fn recovery_and_stop_cannot_report_unoccupied_slots_as_outstanding() {
        let mut session = trial_after("keyboard", true, Recorder::recover);
        time_through(&mut session, "recovery-complete");
        audit(session.log().as_bytes(), &mut Matrix::default()).unwrap();

        // Recovery precedes the acceptance. The final stop follows release.
        for event in [
            "recovery-acquisition-stopped",
            "recovery-history-ready",
            "recovery-complete",
            "acquisition-stopped",
        ] {
            let at = session.place(event);
            session.events[at]["outstanding_segments"] = json!(1);
            fails(&session);
            session.events[at]["outstanding_segments"] = json!(0);
        }
    }

    #[test]
    fn stopping_requires_low_but_can_precede_writer_completion() {
        let mut session = trial("keyboard", true);
        let stopped = session.place("acquisition-stopped");
        session.events[stopped]["outstanding_segments"] = json!(1);
        for event in ["shutdown-requested", "lifecycle", "acquisition-stopped"] {
            let at = session.place(event);
            session.events[at]["monotonic_ns"] = json!(REFUSAL + 1);
            session.move_before(event, "frame-loss");
        }
        audit(session.log().as_bytes(), &mut Matrix::default()).unwrap();

        let stopped = session.place("acquisition-stopped");
        session.events[stopped]["outstanding_segments"] = json!(0);
        fails(&session);
        session.events[stopped]["outstanding_segments"] = json!(1);

        // The last low report must already be in the log at camera closure,
        // even if both events are stamped on the same clock tick.
        session.events[stopped]["monotonic_ns"] = json!(LOW_DONE);
        session.move_before("acquisition-stopped", "acknowledgement");
        fails(&session);
    }

    #[test]
    fn shutdown_and_acquisition_stop_cannot_predate_prior_evidence() {
        for (event, time) in [
            ("shutdown-complete", COMMIT + 1),
            ("shutdown-complete", STORED - 1),
            ("shutdown-complete", STORED + 999_999),
            ("acquisition-stopped", LOW_DONE - 1),
            ("shutdown-requested", STORED - 1),
            ("publication-monitor", STORED),
        ] {
            let mut session = trial("keyboard", true);
            let at = session.place(event);
            session.events[at]["monotonic_ns"] = json!(time);
            assert_eq!(
                audit(session.log().as_bytes(), &mut Matrix::default()),
                Err("session event time went backwards"),
                "{event} at {time}"
            );
        }
    }

    #[test]
    fn incomplete_or_contradictory_evidence_fails() {
        fails(&trial("keyboard", false));
        let mut missing = trial("keyboard", true);
        let startup = missing.place("startup");
        missing.events[startup]["resolved_configuration"]["recording"]["acknowledgement_pulse_ms"] =
            Value::Null;
        fails(&missing);
        for name in ["acknowledgement", "capacity-released", "shutdown-complete"] {
            let mut session = trial("keyboard", true);
            let index = session.place(name);
            let missing = session.events.remove(index);
            fails(&session);
            session.events.insert(index, missing.clone());
            session.events.insert(index, missing);
            fails(&session);
        }
    }

    #[test]
    fn check_the_command_times_slot_counts_and_outputs() {
        for (name, field, wrong) in [
            ("acknowledgement", "high_started_ns", json!(HIGH + 1)),
            ("acknowledgement", "low_started_ns", json!(LOW - 1)),
            ("acknowledgement", "low_completed_ns", json!(0)),
            ("request", "outstanding_segments", json!(0)),
            ("request", "detected_ns", json!(REFUSAL + 1)),
            ("request", "decision_timestamp_ns", json!(REFUSAL + 1)),
            ("writer-start", "outstanding_segments", json!(0)),
            ("capacity-released", "outstanding_segments", json!(1)),
            (
                "shutdown-complete",
                "acknowledgement_output",
                json!("unknown"),
            ),
            ("shutdown-complete", "frame_triggers_stopped", json!(false)),
        ] {
            let mut session = trial("keyboard", true);
            let index = session.place(name);
            session.events[index][field] = wrong;
            fails(&session);
        }
        let mut session = trial("keyboard", true);
        for event in &mut session.events {
            if event["event"] == "acknowledgement" {
                event["high_started_ns"] = json!(COMMIT - 1);
            }
        }
        fails(&session);
    }
}
