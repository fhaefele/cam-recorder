//! Audit retained Rust recorder logs, one or more sessions per trigger matrix.
//!
//! cargo run -p cam-recorder-events --example qualify-triggers -- runtime.jsonl ...
//!
//! No file named inside a log is opened. Use the run report separately to check
//! the files and a scope to measure the actual edges on the acknowledgement pin.

use cam_recorder_events::{
    Acknowledgement, AcknowledgementPhase, Capacity, Decision, EventBody, EventId, HostNanos,
    LogReader, ReadLimits, Record, RejectionReason, Request, RequestRoute, RequestSource,
    SessionEnd,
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
    progress: Progress,
}

enum Progress {
    Accepted,
    Issued(HostNanos, HostNanos),
    Completed(HostNanos),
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
                Progress::Completed(done)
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
    keyboard: Option<String>,
    gpio: Option<&'static str>,
}

impl Settings {
    fn read(config: &Map<String, Value>) -> Option<Self> {
        let recording = config.get("recording")?;
        let limit = recording.get("recording_capacity")?.as_u64()?;
        let ms = recording.get("acknowledgement_pulse_ms")?.as_f64()?;
        let pulse = Duration::try_from_secs_f64(ms / 1000.0).ok()?;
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
            keyboard,
            gpio,
        })
    }

    fn check(&self, request: &Request, now: HostNanos) -> Result<(), &'static str> {
        let input = match request.source {
            RequestSource::Keyboard => self.keyboard.as_deref(),
            RequestSource::FrontGpi0 => self.gpio,
            _ => None,
        };
        if input != Some(request.configured_input.as_str()) {
            return Err("request does not match an enabled input");
        }
        if request.detected_ns > request.decision_timestamp_ns
            || request.decision_timestamp_ns > now
        {
            return Err("decision outside request interval");
        }
        Ok(())
    }
}

fn occupancy(capacity: Capacity, limit: u64, pending: usize) -> Result<(), &'static str> {
    if capacity.recording_capacity.get() != limit
        || capacity.outstanding_segments != pending as u64
        || capacity.outstanding_segments > limit
    {
        return Err("slot counts disagree with acceptances and releases");
    }
    Ok(())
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
    // A refusal can belong to an older revision. A recovery repeats startup
    // within the same run and requires a fresh acknowledgement announcement.
    let mut revisions = HashMap::<u64, Settings>::new();
    let mut announced = None;
    let mut last_commit = HostNanos(0);
    // The acknowledgement output is shared even when several writers are busy.
    let mut low_since = Some(HostNanos(0));
    for entry in log.by_ref() {
        let event = entry
            .content
            .ok()
            .and_then(Record::into_event)
            .ok_or("damaged, unsupported or oversized log")?;
        let now = event.monotonic_ns;
        let revision = event.configuration_revision;
        let acquisition = event.acquisition_index;
        match event.body {
            EventBody::Startup(startup) => {
                if revisions.is_empty() && !totals.runs.insert(startup.run_id) {
                    return Err("duplicate run across logs");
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
            EventBody::FrontGpioStartup(gpio) if !gpio.front_gpi1_high => {
                return Err("front GPIO reference input was low");
            }
            EventBody::AcknowledgementStartup(route) => {
                if !route.validated || !route.details.gpio.front_gpi1_high {
                    return Err("unsound acknowledgement route");
                }
                announced = Some((acquisition, route));
            }
            EventBody::ConfigurationApplied(change) => {
                let settings = Settings::read(&change.resolved_configuration)
                    .ok_or("missing or invalid recording settings")?;
                revisions.insert(revision, settings);
            }
            EventBody::Request(request) => {
                let settings = revisions.get(&revision).ok_or("request without settings")?;
                settings.check(&request, now)?;
                let limit = settings.limit;
                let counts = totals.source(&request.source)?;
                match request.decision {
                    Decision::Accepted {
                        segment,
                        boundary_committed_ns: committed,
                    } => {
                        let Some((index, route)) = &announced else {
                            return Err("missing acknowledgement route");
                        };
                        if *index != acquisition
                            || matches!(&request.route, RequestRoute::Changed(new) if new.as_ref() != Some(route))
                        {
                            return Err("unconfirmed acknowledgement route");
                        }
                        if request.decision_timestamp_ns > committed || committed > now {
                            return Err("boundary commitment outside request interval");
                        }
                        if low_since.take().is_none_or(|low| committed < low) {
                            return Err("overlapping acknowledgements");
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
            EventBody::WriterStart(writer)
                if writer.outstanding_segments != pending.len() as u64 =>
            {
                return Err("writer slot count disagrees with accepted requests");
            }
            EventBody::WriterComplete(writer) => {
                let segment = pending
                    .get_mut(&writer.segment.event_id)
                    .ok_or("orphan publication")?;
                if !matches!(segment.progress, Progress::Completed(done) if done <= now) {
                    return Err("publication without completed acknowledgement");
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

    fn trial(source: &str, valid: bool) -> Recorder {
        let (run, input) = match source {
            "keyboard" => (1, "Ctrl+R"),
            "front-gpi0" => (2, "rising-edge"),
            _ => unreachable!(),
        };
        let mut recorder = Recorder::of_run(run);
        recorder.open();
        let request = recorder.events.len();
        recorder.accept();
        recorder.capture(valid);
        recorder.reject();
        recorder.finish(None);
        let mut recorder = recorder.stop();
        for (index, event) in recorder.events.iter_mut().enumerate() {
            if event.get("recording_capacity").is_some() {
                event["recording_capacity"] = json!(1);
            }
            if event["event"] == "startup" {
                let recording = &mut event["resolved_configuration"]["recording"];
                recording["recording_capacity"] = json!(1);
                recording["acknowledgement_pulse_ms"] = json!(1.25);
                recording["keyboard_enabled"] = json!(true);
                recording["keyboard_binding"] = json!("Ctrl+R");
                recording["front_gpio_enabled"] = json!(true);
                recording["front_gpio_active_edge"] = json!("rising");
            }
            if event["event"] == "request" {
                event["source"] = json!(source);
                event["configured_input"] = json!(input);
                if event["decision"] == "accepted" {
                    event["detected_ns"] = json!(5000);
                    event["decision_timestamp_ns"] = json!(5100);
                    event["boundary_committed_ns"] = json!(5200);
                } else {
                    event["detected_ns"] = json!(1_300_000);
                    event["decision_timestamp_ns"] = json!(1_300_100);
                    event["decision"] = json!("writer_busy");
                    event["rejection_reason"] = json!("writer_busy");
                }
            }
            if event["event"] == "acknowledgement" {
                event["high_started_ns"] = json!(5400);
                event["high_completed_ns"] = json!(5500);
                if event["phase"] == "completed" {
                    event["low_started_ns"] = json!(1_255_500);
                    event["low_completed_ns"] = json!(1_255_600);
                }
            }
            if index >= request {
                event["monotonic_ns"] = json!(2_000_000 + index);
            }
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
            assert_eq!(
                counts.longest_to_publication_ns,
                session.last("writer-complete")["monotonic_ns"]
                    .as_u64()
                    .unwrap()
                    - 5200
            );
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
    fn a_low_reference_in_either_startup_event_disqualifies_the_run() {
        let mut session = trial("front-gpi0", true);
        let gpio = session.place("front-gpio-startup");
        session.events[gpio]["front_gpi1_high"] = json!(false);
        fails(&session);

        let mut session = trial("keyboard", true);
        let route = session.place("acknowledgement-startup");
        assert_eq!(session.events[route]["validated"], json!(true));
        session.events[route]["details"]["front_gpi1_high"] = json!(false);
        fails(&session);
    }

    #[test]
    fn command_completion_cannot_follow_its_log_event() {
        for (phase, early) in [("command-issued", 5499), ("completed", 1_255_599)] {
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
    fn the_decision_requires_a_full_slot_even_if_detection_was_earlier() {
        let mut session = trial("keyboard", true);
        let refused = session.place("request");
        session.events[refused]["detected_ns"] = json!(5000);
        audit(session.log().as_bytes(), &mut Matrix::default()).unwrap();
        session.events[refused]["decision_timestamp_ns"] = json!(5199);
        fails(&session);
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
            ("acknowledgement", "high_started_ns", json!(5401)),
            ("acknowledgement", "low_started_ns", json!(1_255_499)),
            ("acknowledgement", "low_completed_ns", json!(0)),
            ("request", "outstanding_segments", json!(0)),
            ("request", "detected_ns", json!(1_300_101)),
            ("request", "decision_timestamp_ns", json!(3_000_000)),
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
                event["high_started_ns"] = json!(5199);
            }
        }
        fails(&session);
    }
}
