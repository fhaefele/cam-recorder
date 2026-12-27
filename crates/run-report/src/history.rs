//! What the log of a session says, read line by line.

use crate::{
    Excerpt, Incidents, Tally,
    clock::{Position, SinceStart},
    counters::{self, Readings},
    faults::{self, Doubt, Faults, Place},
    harmless::Meaning,
    incidents::Described,
    problems::{Problems, shortened},
};
use cam_recorder_events::{
    AcknowledgementPhase, Conflict, Decision, Decoded, EventBody, EventId, FrameLoss, HostNanos,
    LineProblem, LogReader, LoggedRecording, PerCamera, ReadLimits, Record, Request, SegmentRef,
    SessionEnd, ShutdownComplete, UnknownEnd, Validity,
};
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, HashMap, hash_map::Entry},
    fmt,
    io::BufRead,
    num::NonZeroU64,
};

pub(crate) const MAX_CAMERAS: usize = 16;
pub(crate) const MAX_ID_BYTES: usize = 512;

/// What a log says about a session, whether or not it is true.
#[derive(Debug)]
pub(crate) struct History {
    pub(crate) requests: Vec<LoggedRequest>,
    by_id: HashMap<EventId, usize>,
    /// The request that reserved a file name.
    by_name: HashMap<String, usize>,
    pub(crate) rejected: Tally,
    pub(crate) sources: Tally,
    pub(crate) revisions: BTreeMap<u64, LoggedSettings>,
    /// The serial numbers in the first settings.
    pub(crate) cameras: Vec<String>,
    /// How many cameras the last start had.
    camera_count: Option<u64>,
    /// The revision that each settings file must hold, by the name of the file.
    pub(crate) saved_settings: BTreeMap<String, u64>,
    pub(crate) incidents: Incidents,
    pub(crate) faults: Faults,
    pub(crate) readings: Readings,
    /// The first acquisition that started and whose end has no event.
    without_stop: Option<NonZeroU64>,
    running: Option<NonZeroU64>,
    pub(crate) events: BTreeMap<&'static str, u64>,
    pub(crate) unknown_events: Tally,
    pub(crate) unreadable_lines: u64,
    pub(crate) first_ns: Option<HostNanos>,
    pub(crate) last_ns: Option<HostNanos>,
    pub(crate) shutdown: Option<ShutdownComplete>,
    pub(crate) end: SessionEnd,
    /// Nothing in the log was read because it has this version, or none.
    pub(crate) other_version: Option<Option<String>>,
    /// Lines about recordings for which there was no room.
    pub(crate) lines_left_out: u64,
    held_bytes: usize,
    max_held_bytes: usize,
}

/// An accepted request with everything that the log says about its recording.
#[derive(Debug)]
pub(crate) struct LoggedRequest {
    /// The first line about it, counted from 1.
    pub(crate) line: u64,
    pub(crate) recording: LoggedRecording,
    /// Nothing if the line that accepts it is missing.
    pub(crate) acceptance: Option<Acceptance>,
    /// Why the recording was not stored, or not as valid.
    pub(crate) cause: Option<Excerpt>,
    /// The images that were captured, by serial number.
    pub(crate) frame_counts: Option<PerCamera<u64>>,
    pub(crate) steps: Steps,
    pub(crate) doubt: Option<Doubt>,
    pub(crate) conflict: Option<LoggedConflict>,
}

/// The events that every stored recording has besides those with its result.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Steps {
    pub(crate) acknowledged: bool,
    pub(crate) writing_started: bool,
    pub(crate) capacity_released: bool,
}

#[derive(Debug)]
pub(crate) struct Acceptance {
    pub(crate) source: Excerpt,
    pub(crate) configured_input: Excerpt,
    pub(crate) detected_ns: HostNanos,
    pub(crate) decided_ns: HostNanos,
    pub(crate) committed_ns: HostNanos,
}

/// The first line about a recording that contradicts the ones before it.
#[derive(Debug)]
pub(crate) struct LoggedConflict {
    pub(crate) line: u64,
    pub(crate) conflict: Conflict,
    /// The line needs another one before it that is missing. It says nothing
    /// that another line denies.
    pub(crate) only_lacks_line: bool,
}

/// Settings as the session applied them.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LoggedSettings {
    pub(crate) line: u64,
    pub(crate) sha256: Excerpt,
    /// Not in every event with settings.
    pub(crate) requested_sha256: Option<Excerpt>,
    pub(crate) capture: Capture,
}

/// What the settings say about the images of a recording.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Capture {
    pub(crate) frame_rate_hz: Option<f64>,
    pub(crate) pre_trigger_frames: Option<u64>,
    pub(crate) post_trigger_frames: Option<u64>,
}

impl Capture {
    fn of(settings: &Map<String, Value>) -> Self {
        let value = |section: &str, key: &str| settings.get(section)?.get(key);
        let frames = |key| value("recording", key)?.as_u64();
        Self {
            frame_rate_hz: value("hardware", "frame_rate_hz").and_then(Value::as_f64),
            pre_trigger_frames: frames("pre_trigger_frames"),
            post_trigger_frames: frames("post_trigger_frames"),
        }
    }
}

impl LoggedSettings {
    fn agrees(&self, other: &Self) -> bool {
        let requested = self
            .requested_sha256
            .as_ref()
            .zip(other.requested_sha256.as_ref());
        self.sha256 == other.sha256 && requested.is_none_or(|(a, b)| a == b)
    }
}

impl LoggedRequest {
    pub(crate) fn id(&self) -> &EventId {
        &self.recording.segment().event_id
    }

    fn disagrees(&mut self, line: u64, conflict: Conflict, has_damage: bool) {
        self.conflict.get_or_insert(LoggedConflict {
            line,
            conflict,
            only_lacks_line: match conflict {
                Conflict::NoVerdict => true,
                // Without damage, two lines name different recordings.
                Conflict::NeverAccepted => has_damage,
                _ => false,
            },
        });
    }
}

impl History {
    /// Reads the log to its end, however long it is. Only each line and what is
    /// remembered are limited.
    pub(crate) fn read(log: impl BufRead, max_held_bytes: usize, problems: &mut Problems) -> Self {
        let limits = ReadLimits {
            total_bytes: u64::MAX,
            ..ReadLimits::default()
        };
        let mut reader = LogReader::with_limits(log, limits);
        let mut history = Self::new(max_held_bytes);
        // Lines of other versions before the first event: one, and how many follow.
        let mut first = None;
        let mut last_version = None;
        let mut more = 0;
        for entry in reader.by_ref() {
            let problem = match entry.content {
                Ok(record) => {
                    history.observe(entry.line, &record, problems);
                    continue;
                }
                Err(problem) => problem,
            };
            history.unreadable_lines += 1;
            // What a killed recorder did not write is missing in any case.
            if !matches!(problem, LineProblem::Truncated) {
                history.faults.unreadable(entry.line);
            }
            match problem {
                // The whole log can have this version, which is only one problem.
                LineProblem::UnsupportedVersion(version) if history.has_no_event() => {
                    more += u64::from(first.is_some());
                    first.get_or_insert((entry.line, version.clone()));
                    last_version = version;
                }
                // A recorder that is still running can be in the middle of it.
                LineProblem::Truncated => problems.warning(damaged(entry.line, &problem)),
                problem => problems.error(damaged(entry.line, &problem)),
            }
        }
        history.end = reader.session_end();
        let without_stop = history.without_stop.or(history.running);
        if let (Some(index), SessionEnd::Stopped(_)) = (without_stop, history.end) {
            problems.warning(format!(
                "The log does not tell how acquisition {index} ended, so its faults and counts \
                 are not all known"
            ));
        }
        if let Some((line, version)) = first {
            if history.has_no_event() {
                // The reader stops at a version that a second line confirms.
                let version = last_version.map(|version| shortened(version.to_string()));
                history.other_version = Some(version);
            } else {
                problems.error(damaged(line, &LineProblem::UnsupportedVersion(version)));
                if more > 0 {
                    problems.error(format!(
                        "{more} more lines before the first event have an \
                         unsupported event_version"
                    ));
                }
            }
        }
        history
    }

    fn new(max_held_bytes: usize) -> Self {
        Self {
            requests: Vec::new(),
            by_id: HashMap::new(),
            by_name: HashMap::new(),
            rejected: Tally::default(),
            sources: Tally::default(),
            revisions: BTreeMap::new(),
            cameras: Vec::new(),
            camera_count: None,
            saved_settings: BTreeMap::new(),
            incidents: Incidents::default(),
            faults: Faults::default(),
            readings: Readings::default(),
            without_stop: None,
            running: None,
            events: BTreeMap::new(),
            unknown_events: Tally::default(),
            unreadable_lines: 0,
            first_ns: None,
            last_ns: None,
            shutdown: None,
            end: SessionEnd::Unknown(UnknownEnd::NotRead),
            other_version: None,
            lines_left_out: 0,
            held_bytes: 0,
            max_held_bytes,
        }
    }

    fn has_no_event(&self) -> bool {
        self.first_ns.is_none()
    }

    /// The log has one whole session without a contradiction.
    pub(crate) fn is_whole(&self) -> bool {
        matches!(self.end, SessionEnd::Stopped(_)) && self.lines_left_out == 0
    }

    /// The request that reserved the name of a finished recording.
    pub(crate) fn request_named(&self, name: &str) -> Option<usize> {
        self.by_name.get(name).copied()
    }

    pub(crate) fn request_with_id(&self, id: &Excerpt) -> Option<usize> {
        let found = EventId::new(id.as_str()).ok()?;
        let index = *self.by_id.get(&found)?;
        // An excerpt can be shorter than the path in the file.
        (Excerpt::new(found.as_str()) == *id).then_some(index)
    }

    pub(crate) fn accepted(&self) -> u64 {
        let accepted = self.requests.iter().filter(|one| one.acceptance.is_some());
        accepted.count() as u64
    }

    pub(crate) fn event_count(&self) -> u64 {
        self.events.values().sum::<u64>() + self.unknown_events.total()
    }

    fn observe(&mut self, line: u64, record: &Record, problems: &mut Problems) {
        self.first_ns.get_or_insert(record.monotonic_ns);
        self.last_ns = Some(record.monotonic_ns);
        let body = match &record.body {
            Decoded::Event(body) => body,
            Decoded::Unknown => return self.unknown_events.add(&record.name),
            Decoded::Invalid(reason) => {
                self.unreadable_lines += 1;
                self.faults.unreadable(line);
                return problems.error(damaged(line, &format!("{}: {reason}", record.name)));
            }
        };
        *self.events.entry(body.name()).or_default() += 1;
        let meaning = Meaning::of(body, self.has_started());
        self.incidents.observe(line, record, body, meaning);
        let at = self.position(line, record);
        self.faults(at, record, body);
        let revision = record.configuration_revision;
        match body {
            EventBody::Request(request) => self.request(line, request),
            EventBody::AcquisitionStopped(_) => {
                self.running
                    .take_if(|index| *index == record.acquisition_index);
            }
            EventBody::Startup(startup) => {
                let before = self.running.replace(record.acquisition_index);
                self.without_stop = self.without_stop.or(before);
                self.camera_count = Some(startup.camera_count);
                let settings = LoggedSettings {
                    line,
                    sha256: Excerpt::new(&startup.configuration_sha256),
                    requested_sha256: Some(Excerpt::new(&startup.requested_configuration_sha256)),
                    capture: Capture {
                        frame_rate_hz: startup.frame_rate_hz,
                        pre_trigger_frames: Some(startup.pre_trigger_frames),
                        post_trigger_frames: Some(startup.post_trigger_frames),
                    },
                };
                if self.cameras.is_empty() {
                    self.cameras = cameras(&startup.resolved_configuration);
                }
                let path = &startup.effective_configuration_path;
                self.settings(revision, settings, path, problems);
            }
            EventBody::ConfigurationApplied(applied) => {
                let settings = LoggedSettings {
                    line,
                    sha256: Excerpt::new(&applied.configuration_sha256),
                    requested_sha256: None,
                    capture: Capture::of(&applied.resolved_configuration),
                };
                self.settings(revision, settings, &applied.snapshot, problems);
            }
            EventBody::ShutdownComplete(shutdown) => self.shutdown = Some(shutdown.clone()),
            _ => {
                if let Some(segment) = body.segment() {
                    self.recording(line, segment, body);
                }
            }
        }
    }

    /// Whether an acquisition was announced, after which requests are possible.
    pub(crate) fn has_started(&self) -> bool {
        self.events.contains_key("startup")
    }

    fn position(&self, line: u64, record: &Record) -> Position {
        Position {
            line,
            time: self.since_start(record.monotonic_ns),
        }
    }

    /// Nothing if the time is before the first event.
    pub(crate) fn since_start(&self, time: HostNanos) -> Option<SinceStart> {
        SinceStart::of(time, self.first_ns?)
    }

    fn faults(&mut self, at: Position, record: &Record, body: &EventBody) {
        self.faults.lost_frame(at, record, body);
        if let EventBody::FrameLoss(FrameLoss::Observed(loss)) = body {
            let camera = std::slice::from_ref(&loss.camera_id);
            self.faults.blame(record, Place::Here, camera);
        }
        match body {
            EventBody::IntegrityCounters(reading) => {
                self.readings.add(reading);
                self.faults.read(record, reading);
            }
            EventBody::PublicationContinuity(event) => {
                let has_risen =
                    |change: &counters::Change| change.before.and(change.after).is_some();
                let recording = body.segment().and_then(|segment| {
                    let index = *self.by_id.get(&segment.event_id)?;
                    Some((index, segment.capture_acquisition_index))
                });
                for change in counters::changes(event).into_iter().filter(has_risen) {
                    self.faults
                        .blame(record, Place::Here, &[change.camera.to_owned()]);
                    let counter = (change.camera, change.counter);
                    let faults = &mut self.faults;
                    let affected = faults.rose_during_handover(at, record, counter, recording);
                    self.doubt(affected);
                }
            }
            _ => {}
        }
        for (fault, place) in faults::in_event(body) {
            let (is_new, affected) = self.faults.observe(at, record, fault, place);
            let described = Described::of(&fault.evidence);
            self.faults.blame(record, place, &described.cameras);
            let is_repeated = !is_new && place != Place::Here;
            if !is_repeated {
                self.incidents
                    .fault(at.line, record, body, fault, described);
            }
            self.doubt(affected);
        }
    }

    fn doubt(&mut self, recordings: Vec<(usize, Doubt)>) {
        for (index, doubt) in recordings {
            self.requests[index].doubt.get_or_insert(doubt);
        }
    }

    fn request(&mut self, line: u64, request: &Request) {
        self.sources.add(request.source.as_str());
        let (segment, committed_ns) = match &request.decision {
            Decision::Rejected { reason, .. } => return self.rejected.add(reason.as_str()),
            Decision::Accepted {
                segment,
                boundary_committed_ns,
            } => (segment, *boundary_committed_ns),
        };
        let Some(accepted) = self.about(line, segment) else {
            return;
        };
        if accepted.acceptance.is_some() {
            // Nothing else is taken from a second acceptance.
            if let Err(conflict) = accepted.recording.accept_again() {
                accepted.disagrees(line, conflict, false);
            }
            return;
        }
        // Another event about it can come first in a damaged log.
        if accepted.recording.segment() != segment {
            accepted.disagrees(line, Conflict::Acceptance, false);
        }
        let acceptance = Acceptance {
            source: Excerpt::new(request.source.as_str()),
            configured_input: Excerpt::new(&request.configured_input),
            detected_ns: request.detected_ns,
            decided_ns: request.decision_timestamp_ns,
            committed_ns,
        };
        let held = acceptance.source.held_bytes() + acceptance.configured_input.held_bytes();
        accepted.acceptance = Some(acceptance);
        self.held_bytes += held;
    }

    fn recording(&mut self, line: u64, segment: &SegmentRef, body: &EventBody) {
        let has_damage = self.unreadable_lines > 0;
        let cameras = self.camera_count;
        let Some(request) = self.about(line, segment) else {
            return;
        };
        if request.acceptance.is_none() {
            request.disagrees(line, Conflict::NeverAccepted, has_damage);
        }
        if let Err(conflict) = request.recording.observe(body, cameras) {
            request.disagrees(line, conflict, has_damage);
        }
        match body {
            EventBody::WriterComplete(complete) => {
                request.cause = match &complete.validity {
                    Validity::Valid => None,
                    Validity::Invalid { cause } => Some(Excerpt::new(cause)),
                };
            }
            EventBody::WriterFailure(failure) => request.cause = Some(Excerpt::new(&failure.error)),
            EventBody::SegmentIncomplete(incomplete) => {
                request.cause = Some(Excerpt::new(&incomplete.failure_cause));
                request.frame_counts = plausible(&incomplete.frame_counts);
            }
            EventBody::CaptureComplete(complete) => {
                request.frame_counts = plausible(&complete.frame_counts);
            }
            EventBody::FrameLoss(FrameLoss::SegmentSummary(_)) => {
                let index = self.by_id[&segment.event_id];
                let acquisition = segment.capture_acquisition_index;
                if let Some(doubt) = self.faults.judged(index, acquisition) {
                    self.requests[index].doubt.get_or_insert(doubt);
                }
                return;
            }
            EventBody::Acknowledgement(event) => {
                request.steps.acknowledged |= event.phase == AcknowledgementPhase::Completed;
                return;
            }
            EventBody::WriterStart(_) => {
                request.steps.writing_started = true;
                return;
            }
            EventBody::CapacityReleased(_) => {
                request.steps.capacity_released = true;
                return;
            }
            _ => return,
        }
        let counts = request.frame_counts.iter().flatten().count();
        let cause = request.cause.as_ref().map_or(0, Excerpt::held_bytes);
        self.held_bytes += cause + counts * MAX_ID_BYTES;
    }

    /// The request that a line is about, or nothing if there is no room.
    fn about(&mut self, line: u64, segment: &SegmentRef) -> Option<&mut LoggedRequest> {
        let id = &segment.event_id;
        if let Some(&index) = self.by_id.get(id) {
            return Some(&mut self.requests[index]);
        }
        if self.held_bytes > self.max_held_bytes {
            self.lines_left_out += 1;
            return None;
        }
        self.held_bytes += 3 * id.as_str().len() + 2 * size_of::<LoggedRequest>();
        let index = self.requests.len();
        let mut request = LoggedRequest {
            line,
            recording: LoggedRecording::new(segment.clone()),
            acceptance: None,
            cause: None,
            frame_counts: None,
            steps: Steps::default(),
            doubt: None,
            conflict: None,
        };
        // Two requests can never have one file.
        let name = LoggedRecording::reserved_name(id).map(|name| self.by_name.entry(name.into()));
        if let Some(Entry::Vacant(entry)) = name {
            entry.insert(index);
        } else {
            request.disagrees(line, Conflict::RecordingPath, false);
        }
        self.by_id.insert(id.clone(), index);
        self.requests.push(request);
        self.requests.last_mut()
    }

    fn settings(
        &mut self,
        revision: u64,
        settings: LoggedSettings,
        path: &str,
        problems: &mut Problems,
    ) {
        let line = settings.line;
        match self.revisions.get_mut(&revision) {
            Some(known) if !known.agrees(&settings) => {
                return problems.error(format!(
                    "Line {line} of the log has other settings for revision {revision} than \
                     line {}",
                    known.line
                ));
            }
            Some(known) => {
                if known.requested_sha256.is_none() {
                    known.requested_sha256 = settings.requested_sha256;
                }
            }
            None if self.held_bytes > self.max_held_bytes => {
                self.lines_left_out += 1;
                return;
            }
            None => {
                let requested = settings.requested_sha256.as_ref();
                self.held_bytes += settings.sha256.held_bytes()
                    + requested.map_or(0, Excerpt::held_bytes)
                    + size_of::<LoggedSettings>();
                self.revisions.insert(revision, settings);
            }
        }
        // The recorder writes the paths of Linux, wherever the report is made.
        let name = path.rsplit_once('/').map_or(path, |(_, name)| name);
        if name.is_empty() || name.len() > MAX_ID_BYTES {
            return problems.error(format!(
                "Line {line} of the log names no file for its settings"
            ));
        }
        if !self.saved_settings.contains_key(name) {
            if self.held_bytes > self.max_held_bytes {
                self.lines_left_out += 1;
                return;
            }
            self.held_bytes += name.len() + 2 * size_of::<(String, u64)>();
        }
        let first = *self.saved_settings.entry(name.into()).or_insert(revision);
        if first != revision {
            problems.error(format!(
                "Line {line} of the log says that {name} has the settings of revision {revision}, \
                 but an earlier line says {first}"
            ));
        }
    }
}

/// The serial numbers in the settings of a session.
fn cameras(settings: &Map<String, Value>) -> Vec<String> {
    let id = |section: &Value| Some(section.get("hardware_id")?.as_str()?.to_owned());
    let ids = settings.values().filter_map(id);
    ids.filter(|id| id.len() <= MAX_ID_BYTES)
        .take(MAX_CAMERAS)
        .collect()
}

/// Nothing if no recorder has so many cameras or such names.
fn plausible(counts: &PerCamera<u64>) -> Option<PerCamera<u64>> {
    let is_plausible =
        counts.len() <= MAX_CAMERAS && counts.keys().all(|camera| camera.len() <= MAX_ID_BYTES);
    is_plausible.then(|| counts.clone())
}

fn damaged(line: u64, problem: &impl fmt::Display) -> String {
    format!("Line {line} of the log cannot be read: {problem}")
}
