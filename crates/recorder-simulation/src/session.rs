//! A session that stores its log and one small file for every recording.

use cam_recorder::FinishedSession;
use cam_recorder_config::LoadedSession;
use cam_recorder_events::{
    AcknowledgementOutput, Capacity, CapacityReleased, CaptureComplete, Decision, Event, EventBody,
    EventId, FrameLoss, HostNanos, Lifecycle, LifecycleState, Machine, RecordStatus,
    RecordingSummary, Request, RequestGate, RequestRoute, RequestSource, SegmentLosses, SegmentRef,
    SessionLog, SessionStart, ShutdownComplete, ShutdownRequested, Startup, StopReason, Stopped,
    TriggerEligibility, Validity, WriterComplete, WriterStart,
};
use cam_recorder_model::RunId;
use cam_recorder_output::RunDirectory;
use std::{
    error::Error,
    io::Write,
    num::NonZeroU64,
    path::Path,
    time::{Duration, Instant, SystemTime},
};

const FIRST: NonZeroU64 = NonZeroU64::MIN;
const LOG_TIMEOUT: Duration = Duration::from_secs(10);

/// Passes every event to the log and to the display, as the recorder does.
struct Reporter<'a> {
    log: SessionLog,
    status: &'a mut RecordStatus,
    started: Instant,
}

impl Reporter<'_> {
    fn emit(&mut self, body: EventBody) -> Result<(), Box<dyn Error>> {
        let event = Event {
            monotonic_ns: self.now(),
            acquisition_index: FIRST,
            configuration_revision: 0,
            body,
        };
        self.log
            .append(&event)
            .map_err(|failure| format!("{failure:?}"))?;
        self.status.event(&event);
        Ok(())
    }

    fn now(&self) -> HostNanos {
        let elapsed = self.started.elapsed().as_nanos();
        HostNanos(u64::try_from(elapsed).unwrap_or(u64::MAX))
    }
}

fn text(path: &Path) -> String {
    path.display().to_string()
}

pub(crate) struct Plan {
    pub segments: u64,
    pub last_is_invalid: bool,
    /// Whether the session ends with the event that has them.
    pub has_totals: bool,
}

pub(crate) fn record(
    loaded: &LoadedSession,
    plan: &Plan,
    wait_for_stop: impl FnOnce(),
    status: &mut RecordStatus,
) -> Result<FinishedSession, Box<dyn Error>> {
    let session = &loaded.session;
    let run_id = RunId::from_bytes([7; 16]);
    let mut run = RunDirectory::create(session.directory(), SystemTime::now())?;
    let run_directory = text(run.path());
    let mut reporter = Reporter {
        log: SessionLog::start(run.create_log()?)?,
        status,
        started: Instant::now(),
    };
    reporter.emit(EventBody::SessionStart(SessionStart {
        configuration_path: text(&loaded.path),
        run_directory: run_directory.clone(),
    }))?;
    let settings_file = run.save_settings(0, session.effective_toml())?;
    reporter.emit(EventBody::Startup(Box::new(startup(
        loaded,
        &run_directory,
        run_id,
        &text(&settings_file.path),
    )?)))?;
    reporter.emit(EventBody::Lifecycle(Lifecycle {
        state: LifecycleState::Armed,
        request_gate: Some(RequestGate::Open),
    }))?;

    let mut recordings = Vec::new();
    let mut summary = RecordingSummary::default();
    for number in 1..=plan.segments {
        let is_valid = !(plan.last_is_invalid && number == plan.segments);
        let number = NonZeroU64::new(number).ok_or("recordings count from 1")?;
        let stem = session.recording_stem(SystemTime::now(), number, run_id)?;
        let file = run.reserve(&stem)?.create()?;
        let path = text(&file.path());
        let segment = SegmentRef {
            event_id: EventId::new(path.clone())?,
            capture_acquisition_index: FIRST,
            configuration_revision: 0,
        };
        accept(&mut reporter, &segment)?;
        writeln!(file.file(), "recording {number}, valid: {is_valid}")?;
        file.publish()?;
        store(&mut reporter, &segment, &path, is_valid)?;
        recordings.push(path);
        if is_valid {
            summary.saved_valid += 1;
        } else {
            summary.saved_invalid += 1;
        }
    }

    wait_for_stop();
    reporter.emit(EventBody::ShutdownRequested(ShutdownRequested {
        reason: StopReason::CtrlC,
    }))?;
    if plan.has_totals {
        reporter.emit(EventBody::ShutdownComplete(ShutdownComplete {
            summary,
            stopped: Stopped {
                acknowledgement_output: AcknowledgementOutput::Low,
                frame_triggers_stopped: Some(true),
                outstanding_segments: 0,
            },
        }))?;
    }
    let report = reporter.log.close(LOG_TIMEOUT);
    if let Some(failure) = report.failure {
        return Err(format!("{failure:?}").into());
    }
    Ok(FinishedSession {
        // The recorder removes the directory of such a run. That is not a matter
        // of its commands, so it stays here.
        run_directory: (!recordings.is_empty()).then_some(run_directory),
        recordings,
    })
}

fn startup(
    loaded: &LoadedSession,
    run_directory: &str,
    run_id: RunId,
    settings_file: &str,
) -> Result<Startup, Box<dyn Error>> {
    let session = &loaded.session;
    let settings = session.settings();
    let recording = &settings.recording;
    Ok(Startup {
        configuration_path: text(&loaded.path),
        run_directory: run_directory.into(),
        run_id: run_id.to_string(),
        filename_template: recording.filename.as_str().into(),
        configuration_sha256: session.sha256().into(),
        effective_configuration_path: settings_file.into(),
        camera_count: settings.cameras.len() as u64,
        capacity: capacity(0),
        frame_rate_hz: Some(settings.hardware.frame_rate_hz),
        pre_trigger_frames: recording.window.pre_trigger_frames().into(),
        post_trigger_frames: recording.window.post_trigger_frames().into(),
        keyboard_binding: None,
        front_gpio_enabled: true,
        resolved_configuration: serde_json::from_str(session.canonical_json())?,
        requested_configuration: serde_json::from_str(session.canonical_json())?,
        requested_configuration_sha256: session.sha256().into(),
        machine: Machine {
            node: "synthetic".into(),
            platform: "synthetic".into(),
            cpu_count: None,
        },
    })
}

fn capacity(outstanding_segments: u64) -> Capacity {
    Capacity {
        recording_capacity: FIRST,
        outstanding_segments,
    }
}

fn accept(reporter: &mut Reporter, segment: &SegmentRef) -> Result<(), Box<dyn Error>> {
    reporter.emit(EventBody::TriggerEligibility(TriggerEligibility {
        eligible: true,
        outstanding_segments: 0,
    }))?;
    let now = reporter.now();
    reporter.emit(EventBody::Request(Box::new(Request {
        source: RequestSource::FrontGpi0,
        detected_ns: now,
        configured_input: "rising".into(),
        decision_timestamp_ns: now,
        capacity: capacity(1),
        route: RequestRoute::Changed(None),
        decision: Decision::Accepted {
            segment: segment.clone(),
            boundary_committed_ns: now,
        },
    })))?;
    reporter.emit(EventBody::CaptureComplete(CaptureComplete {
        segment: segment.clone(),
        frame_counts: Default::default(),
    }))
}

fn store(
    reporter: &mut Reporter,
    segment: &SegmentRef,
    path: &str,
    is_valid: bool,
) -> Result<(), Box<dyn Error>> {
    let (validity, losses) = if is_valid {
        (Validity::Valid, Vec::new())
    } else {
        let cause = "a synthetic loss".to_owned();
        let validity = Validity::Invalid {
            cause: cause.clone(),
        };
        (validity, vec![cause])
    };
    reporter.emit(EventBody::FrameLoss(FrameLoss::SegmentSummary(
        SegmentLosses {
            segment: segment.clone(),
            valid: is_valid,
            losses,
            losses_omitted: 0,
            repeated_failure: false,
        },
    )))?;
    reporter.emit(EventBody::WriterStart(WriterStart {
        segment: segment.clone(),
        path: path.into(),
        outstanding_segments: 1,
    }))?;
    reporter.emit(EventBody::WriterComplete(WriterComplete {
        segment: segment.clone(),
        path: path.into(),
        validity,
        uncompressed_bytes: 1,
        write_duration_seconds: Duration::from_millis(1),
    }))?;
    reporter.emit(EventBody::CapacityReleased(CapacityReleased {
        segment: segment.clone(),
        capacity: capacity(0),
    }))
}
