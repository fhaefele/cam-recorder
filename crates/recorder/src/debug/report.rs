//! Reproduce only the request intervals from an input log. Judge the simulation
//! separately, from its own session log. Never follow paths named by an event.

use cam_recorder_events::{
    Decision, Decoded, DeliveryTiming, EventBody, EventId, FrameLoss, LogReader, PreviewTiming,
    ReadLimits, RecordingSummary, RejectionReason, SessionEnd, WriterTiming, json_document,
    one_line,
};
use rustix::fs::{Mode, OFlags, open};
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    fmt::Write,
    fs::{self, File},
    io::BufReader,
    path::Path,
    time::Duration,
};

#[cfg(test)]
mod tests;

const MAX_REQUESTS: usize = 4096;
const MAX_OFFSET: Duration = Duration::from_secs(3600);

fn log(path: &Path) -> Result<LogReader<BufReader<File>>, String> {
    let limits = ReadLimits {
        total_bytes: 128 << 20,
        ..ReadLimits::default()
    };
    let failed = |error| format!("Cannot open the runtime log ({error})");
    let regular = "The runtime log must be a regular file";
    if !fs::symlink_metadata(path).map_err(failed)?.is_file() {
        return Err(regular.into());
    }
    let flags =
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
    let file = File::from(
        open(path, flags, Mode::empty())
            .map_err(std::io::Error::from)
            .map_err(failed)?,
    );
    let metadata = file.metadata().map_err(failed)?;
    if !metadata.is_file() {
        return Err(regular.into());
    }
    if metadata.len() > limits.total_bytes {
        return Err("The runtime log exceeds 128 MiB".into());
    }
    Ok(LogReader::with_limits(BufReader::new(file), limits))
}

/// The earliest detection in a log coincides with arming. An explicit schedule
/// instead names every offset from arming, including the first one.
pub(super) fn schedule(
    runtime: Option<&Path>,
    triggers_ms: Option<&str>,
) -> Result<Vec<Duration>, String> {
    let mut offsets = Vec::new();
    let mut add = |offset: Duration| {
        if offsets.len() == MAX_REQUESTS {
            return Err("At most 4096 trigger requests can be simulated");
        }
        if offset > MAX_OFFSET {
            return Err("Trigger offsets cannot exceed one hour");
        }
        if offsets.last().is_some_and(|last| offset < *last) {
            return Err("Trigger requests must be in time order");
        }
        offsets.push(offset);
        Ok(())
    };
    match (runtime, triggers_ms) {
        (None, None) => add(Duration::ZERO)?,
        (Some(_), Some(_)) => return Err("Choose a runtime log or explicit trigger times".into()),
        (None, Some(list)) => {
            for item in list.split(',') {
                let ms = item
                    .trim()
                    .parse::<u64>()
                    .map_err(|_| "Expected comma-separated integer milliseconds")?;
                add(Duration::from_millis(ms))?;
            }
        }
        (Some(path), None) => {
            let mut detections = Vec::new();
            for entry in log(path)? {
                let line = entry.line;
                let event = entry
                    .content
                    .ok()
                    .and_then(|row| row.into_event())
                    .ok_or_else(|| format!("Cannot read runtime log event at line {line}"))?;
                if let EventBody::Request(request) = event.body {
                    if detections.len() == MAX_REQUESTS {
                        return Err("At most 4096 trigger requests can be simulated".into());
                    }
                    detections.push(request.detected_ns.0);
                }
            }
            // A newer request can be refused while the earlier request
            // still waits for a filename. Events arrive in decision order.
            detections.sort_unstable();
            for time in &detections {
                add(Duration::from_nanos(*time - detections[0]))?;
            }
        }
    }
    if offsets.is_empty() {
        return Err("The runtime log contains no trigger requests".into());
    }
    Ok(offsets)
}

#[derive(Default, Serialize)]
struct Summary {
    ok: bool,
    run_directory: String,
    input: Value,
    #[serde(flatten)]
    counts: RecordingSummary,
    busy: u64,
    refusals: BTreeMap<String, u64>,
    observation_losses: u64,
    frame_id_gaps: u64,
    integrity_faults: u64,
    loss_events: u64,
    acquisition_error: bool,
    session_trouble: bool,
    camera_count: u64,
    frame_rate_hz: Option<f64>,
    writer_helpers_per_worker: Option<u64>,
    writers: Vec<Writer>,
    delivery: Option<DeliveryTiming>,
    preview: Option<PreviewTiming>,
}

#[derive(Serialize)]
struct Writer {
    request: usize,
    uncompressed_bytes: u64,
    write_duration_seconds: f64,
    timing: Option<Box<WriterTiming>>,
    detection_to_release_ns: Option<u64>,
}

struct Accepted {
    request: usize,
    detected_ns: u64,
    writer: Option<usize>,
}

pub(super) fn report(
    directory: &Path,
    json: bool,
    input: &impl Serialize,
) -> Result<(String, bool), String> {
    let mut reader = log(&directory.join("runtime.jsonl"))?;
    let mut summary = Summary {
        run_directory: directory.display().to_string(),
        input: serde_json::to_value(input).map_err(|error| error.to_string())?,
        ..Summary::default()
    };
    let mut detections = Vec::new();
    let mut pending = HashMap::<EventId, Accepted>::new();
    for entry in reader.by_ref() {
        let row = entry
            .content
            .map_err(|_| format!("Cannot read simulation log line {}", entry.line))?;
        let Decoded::Event(body) = row.body else {
            return Err(format!(
                "Unrecognised simulation event at line {}",
                entry.line
            ));
        };
        match body {
            EventBody::Startup(start) => {
                summary.camera_count = start.camera_count;
                summary.frame_rate_hz = start.frame_rate_hz;
                summary.writer_helpers_per_worker = start.writer_helpers_per_worker;
            }
            EventBody::Request(request) => {
                if detections.len() == MAX_REQUESTS {
                    return Err("The simulation logged too many requests".into());
                }
                let index = detections.len();
                detections.push((request.detected_ns.0, index));
                match request.decision {
                    Decision::Rejected { reason, .. } => {
                        let name = match &reason {
                            RejectionReason::Other(_) => "other",
                            reason => reason.as_str(),
                        };
                        *summary.refusals.entry(name.into()).or_default() += 1;
                        summary.busy += u64::from(reason == RejectionReason::WriterBusy);
                    }
                    Decision::Accepted { segment, .. } => {
                        pending.insert(
                            segment.event_id,
                            Accepted {
                                request: index,
                                detected_ns: request.detected_ns.0,
                                writer: None,
                            },
                        );
                    }
                }
            }
            EventBody::WriterComplete(written) => {
                let slot = pending
                    .get_mut(&written.segment.event_id)
                    .ok_or("Writer completed without a matching request")?;
                if slot.writer.replace(summary.writers.len()).is_some() {
                    return Err("Repeated writer completion".into());
                }
                summary.writers.push(Writer {
                    request: slot.request,
                    uncompressed_bytes: written.uncompressed_bytes,
                    write_duration_seconds: written.write_duration_seconds.as_secs_f64(),
                    timing: written.timing,
                    detection_to_release_ns: None,
                });
            }
            EventBody::CapacityReleased(released) => {
                let slot = pending
                    .remove(&released.segment.event_id)
                    .ok_or("Unexpected slot release")?;
                if let Some(index) = slot.writer {
                    summary.writers[index].detection_to_release_ns =
                        row.monotonic_ns.0.checked_sub(slot.detected_ns);
                }
            }
            EventBody::CameraTiming(snapshot) => {
                // Consecutive delivery windows overlap. Preview counters are
                // cumulative. Keep the latest of each, never sum the samples.
                if let Some(delivery) = snapshot.delivery {
                    summary.delivery = Some(delivery);
                }
                if let Some(preview) = snapshot.preview {
                    summary.preview = Some(preview);
                }
            }
            EventBody::AcquisitionStopped(stop) => {
                summary.observation_losses = summary
                    .observation_losses
                    .saturating_add(stop.observation_losses);
                for camera in stop.camera_timing.values() {
                    summary.frame_id_gaps =
                        summary.frame_id_gaps.saturating_add(camera.frame_id_gaps);
                }
                summary.acquisition_error |= stop.frame_triggers_stopped != Some(true)
                    || stop.transport_counter_error.is_some()
                    || stop.preview_failure_message.is_some()
                    || !stop.integrity_faults.is_empty();
            }
            EventBody::IntegrityFault(_) => summary.integrity_faults += 1,
            EventBody::FrameLoss(FrameLoss::Observed(_)) => summary.loss_events += 1,
            EventBody::PreviewFailure(_) | EventBody::RecoveryStarted(_) => {
                summary.acquisition_error = true
            }
            _ => {}
        }
    }
    summary.counts = match reader.session_end() {
        SessionEnd::Stopped(counts) => counts,
        SessionEnd::Unknown(reason) => {
            return Err(format!("Cannot verify the simulation because {reason}"));
        }
    };
    // Rank every detection, including refusals. The decision index breaks
    // ties and links a writer to its request even if writers finish out of order.
    detections.sort_unstable();
    let mut numbers = vec![0; detections.len()];
    for (rank, (_, index)) in detections.into_iter().enumerate() {
        numbers[index] = rank + 1;
    }
    for writer in &mut summary.writers {
        writer.request = numbers[writer.request];
    }
    summary.session_trouble = reader.reported_trouble().is_some();
    summary.ok = !summary.session_trouble
        && !summary.acquisition_error
        && summary.observation_losses == 0
        && summary.loss_events == 0
        && summary.frame_id_gaps == 0
        && summary.integrity_faults == 0
        && summary.input["requests"].as_u64() == Some(numbers.len() as u64)
        && pending.is_empty()
        && summary.counts.saved_valid > 0
        && summary.counts.accepted() == summary.counts.saved_valid;
    let text = if json {
        json_document(&summary)
    } else {
        summary.text()
    };
    Ok((text, summary.ok))
}

impl Summary {
    fn text(&self) -> String {
        let mut text = String::new();
        let counts = self.counts;
        let verdict = if self.ok { "passed" } else { "failed" };
        writeln!(
            text,
            "Simulation {verdict} in {}",
            one_line(&self.run_directory)
        )
        .unwrap();
        if let Some(options) = self.input.as_object() {
            write!(text, "Input").unwrap();
            for (key, value) in options {
                write!(text, "  {key}={value}").unwrap();
            }
            writeln!(text).unwrap();
        }
        writeln!(
            text,
            "Requests    {} accepted, {} rejected, {} writer busy",
            counts.accepted(),
            counts.rejected,
            self.busy
        )
        .unwrap();
        for (reason, count) in &self.refusals {
            writeln!(text, "  {reason}  {count}").unwrap();
        }
        writeln!(
            text,
            "Recordings  {} valid, {} invalid, {} incomplete, {} publication failures",
            counts.saved_valid,
            counts.saved_invalid,
            counts.incomplete,
            counts.publication_failures
        )
        .unwrap();
        writeln!(
            text,
            "Capture     {} observation losses, {} frame ID gaps, {} integrity faults",
            self.observation_losses, self.frame_id_gaps, self.integrity_faults
        )
        .unwrap();
        if let Some(helpers) = self.writer_helpers_per_worker {
            writeln!(text, "Helpers per writer  {helpers}").unwrap();
        }
        let ms = |ns: u64| ns as f64 / 1e6;
        for writer in &self.writers {
            write!(
                text,
                "Request {}  writer {:.3} ms, {} uncompressed bytes",
                writer.request,
                writer.write_duration_seconds * 1e3,
                writer.uncompressed_bytes
            )
            .unwrap();
            if let Some(delay) = writer.detection_to_release_ns {
                write!(text, ", detection to release {:.3} ms", ms(delay)).unwrap();
            }
            writeln!(text).unwrap();
            if let Some(t) = &writer.timing {
                let store = &t.store;
                writeln!(text, "  Queue {:.3} ms, initial store {:.3} ms, publication wait {:.3} ms, publish {:.3} ms", ms(t.queue_wait_ns), ms(t.initial_store_ns), ms(t.publication_wait_ns), ms(t.publication_ns)).unwrap();
                writeln!(text, "  Images {:.3} ms including summed compression work {:.3} ms across {} helpers and chunk writes {:.3} ms (overlap possible)", ms(store.image_stage_ns), ms(store.compression_work_ns), store.compression_helpers, ms(store.chunk_write_ns)).unwrap();
                writeln!(
                    text,
                    "  Verify incomplete {:.3} ms, verify complete {:.3} ms, sync {:.3} ms",
                    ms(store.verify_incomplete_ns),
                    ms(store.verify_complete_ns),
                    ms(store.sync_ns)
                )
                .unwrap();
            }
        }
        if let Some(d) = &self.delivery {
            writeln!(text, "Latest delivery sample of {} groups", d.groups).unwrap();
            for (name, sample) in [
                ("Slot", &d.slot),
                ("Copy", &d.copy),
                ("Backlog", &d.backlog),
            ] {
                writeln!(
                    text,
                    "  {name} p50 {:.3} ms, p99 {:.3} ms, max {:.3} ms, {} late",
                    ms(sample.p50_ns),
                    ms(sample.p99_ns),
                    ms(sample.max_ns),
                    sample.late
                )
                .unwrap();
            }
        }
        if let Some(p) = &self.preview {
            writeln!(text, "Live sample over {:.3} s   {} clients, {} groups encoded in {:.3} ms, {} image responses, {} groups dropped", p.elapsed_ns as f64 / 1e9, p.clients, p.encoded_groups, ms(p.encode_ns), p.image_responses, p.dropped_groups).unwrap();
        }
        text
    }
}
