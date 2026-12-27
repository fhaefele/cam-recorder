//! What the log of a session says, read line by line.

use crate::{
    Excerpt, Incidents, Tally,
    clock::{Position, SinceStart},
    conflicts::{Verdict, only_lacks_line},
    counters::{self, Readings},
    faults::{self, Doubt, Faults, Place},
    harmless::Meaning,
    incidents::Described,
    logged_settings::LoggedSettings,
    problems::{Problems, shortened},
};
use cam_recorder_events::{
    AcknowledgementPhase, AcquisitionStopped, Conflict, Decision, Decoded, EventBody, EventId,
    FaultEvidence, FrameLoss, HostNanos, LineProblem, LogReader, LoggedRecording, PerCamera,
    Record, Request, SegmentRef, SessionEnd, ShutdownComplete, TransportCounters, Validity,
};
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
    pub(crate) settings: LoggedSettings,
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
    pub(crate) verdict: Verdict,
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
    /// When the acknowledgement output was switched on.
    acknowledged_ns: Option<[HostNanos; 2]>,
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

impl LoggedRequest {
    pub(crate) fn id(&self) -> &EventId {
        &self.recording.segment().event_id
    }

    fn disagrees(&mut self, line: u64, conflict: Conflict, has_damage: bool) {
        self.conflict.get_or_insert(LoggedConflict {
            line,
            conflict,
            only_lacks_line: only_lacks_line(conflict, has_damage),
        });
    }
}

impl History {
    /// Reads the log to its end, however long it is. Only each line and what is
    /// remembered are limited.
    pub(crate) fn read(log: impl BufRead, max_held_bytes: usize, problems: &mut Problems) -> Self {
        let mut reader = LogReader::new(log);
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
        history.verdict = Verdict::of(&reader);
        if let Some((line, conflict)) = history.verdict.contradiction() {
            history.contradicts(line, &conflict, problems);
        }
        if let Some((revision, line)) = history.settings.never_told()
            && history.is_whole()
            && history.has_started()
        {
            let what = format!("has the settings revision {revision}, but no line tells of it");
            history.contradicts(line, &what, problems);
        }
        let without_stop = history.without_stop.or(history.running);
        if let (Some(index), SessionEnd::Stopped(_)) = (without_stop, history.verdict.end) {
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
            settings: LoggedSettings::default(),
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
            verdict: Verdict::not_read(),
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
        matches!(self.verdict.end, SessionEnd::Stopped(_)) && self.lines_left_out == 0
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
        if self.settings.is_tuning() {
            self.faults.restarted(record.acquisition_index);
        }
        self.faults(at, record, body, problems);
        let revision = record.configuration_revision;
        self.settings(line, revision, body, problems);
        self.compare_names(line, record, problems);
        match body {
            EventBody::Request(request) => self.request(line, request),
            EventBody::AcquisitionStopped(_) => {
                self.running
                    .take_if(|index| *index == record.acquisition_index);
            }
            EventBody::Startup(startup) => {
                let before = self.running.replace(record.acquisition_index);
                self.without_stop = self.without_stop.or(before);
                let path = &startup.effective_configuration_path;
                self.saved(line, revision, path, problems);
            }
            EventBody::ConfigurationApplied(applied) => {
                self.saved(line, revision, &applied.snapshot, problems);
            }
            EventBody::ShutdownComplete(shutdown) => self.shutdown = Some(shutdown.clone()),
            _ => {
                if let Some(segment) = body.segment() {
                    self.recording(line, segment, body, problems);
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

    fn faults(&mut self, at: Position, record: &Record, body: &EventBody, problems: &mut Problems) {
        if !self.faults.is_in_order(record, body) {
            let what = "tells what happened to the images, but is older than such a line before it";
            self.contradicts(at.line, &what, problems);
        }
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
                let recording = self.recording_of(body);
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
        for values in counters::values(record, body) {
            for (camera, counters) in values.cameras {
                if values.are_compared {
                    self.faults.explain(values.acquisition, camera, counters);
                } else {
                    let values = (values.acquisition, &**camera, counters);
                    self.compare(at, record, values, problems);
                }
            }
        }
        for (fault, place) in faults::in_event(body) {
            if let FaultEvidence::Transport(fault) = &fault.evidence {
                if place == Place::Here {
                    let values = (record.acquisition_index, &*fault.camera_id, &fault.before);
                    self.compare(at, record, values, problems);
                }
                if let Some(counter) = counters::wrong_increment(fault) {
                    let what = format!("gives another increment of {counter} than its values show");
                    self.contradicts(at.line, &what, problems);
                }
            }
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
        if let EventBody::AcquisitionStopped(stopped) = body {
            self.compare_totals(at.line, record.acquisition_index, stopped, problems);
        }
    }

    /// Compares values of the transport counters with those before them. The
    /// recorder tells of a fault if one rises, unless it stops before.
    fn compare(
        &mut self,
        at: Position,
        record: &Record,
        (acquisition, camera, values): (NonZeroU64, &str, &TransportCounters),
        problems: &mut Problems,
    ) {
        for found in self.faults.compare(acquisition, camera, values) {
            let counter = found.counter.name();
            problems.warning(format!(
                "Line {} of the log has the value {} for {counter} of camera {camera}, but no line \
                 before it tells of a change from {}",
                at.line, found.found, found.known
            ));
            self.faults.blame(record, Place::Here, &[camera.to_owned()]);
            let affected = self.faults.rose_untold(at, acquisition);
            self.doubt(affected);
        }
    }

    /// The recording that an event is about, with its acquisition.
    fn recording_of(&self, body: &EventBody) -> Option<(usize, NonZeroU64)> {
        let segment = body.segment()?;
        let index = *self.by_id.get(&segment.event_id)?;
        Some((index, segment.capture_acquisition_index))
    }

    /// Compares what the end of an acquisition counts with the other lines.
    fn compare_totals(
        &mut self,
        line: u64,
        acquisition: NonZeroU64,
        stopped: &AcquisitionStopped,
        problems: &mut Problems,
    ) {
        let timings = &stopped.camera_timing;
        let has_other_count = timings.iter().any(|(camera, timing)| {
            stopped.observed_counts.get(camera).copied().unwrap_or(0) != timing.observed_frames
        });
        if has_other_count {
            let what = "gives two different numbers of observed frames";
            self.contradicts(line, &what, problems);
        }
        let has_loss = stopped.observation_losses > 0
            || timings.values().any(|timing| timing.frame_id_gaps > 0);
        if has_loss && !self.faults.has_loss(acquisition) {
            let what = "counts lost frames, but no line tells of them";
            self.contradicts(line, &what, problems);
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

    fn recording(
        &mut self,
        line: u64,
        segment: &SegmentRef,
        body: &EventBody,
        problems: &mut Problems,
    ) {
        let has_damage = self.unreadable_lines > 0;
        let cameras = self.settings.camera_count();
        let Some(request) = self.about(line, segment) else {
            return;
        };
        if request.acceptance.is_none() {
            request.disagrees(line, Conflict::NeverAccepted, has_damage);
        }
        if let Err(conflict) = request.recording.observe(body, cameras) {
            request.disagrees(line, conflict, has_damage);
        }
        let counts = match body {
            EventBody::CaptureComplete(complete) => Some(&complete.frame_counts),
            EventBody::SegmentIncomplete(incomplete) => Some(&incomplete.frame_counts),
            _ => None,
        };
        if let Some(counts) = counts.and_then(plausible) {
            let first = request.frame_counts.get_or_insert_with(|| counts.clone());
            if *first != counts {
                request.disagrees(line, Conflict::FrameCounts, has_damage);
            }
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
            }
            EventBody::CaptureComplete(_) => {}
            EventBody::FrameLoss(FrameLoss::SegmentSummary(_)) => {
                // The one that it was accepted in, so that there is only one.
                let acquisition = request.recording.segment().capture_acquisition_index;
                let index = self.by_id[&segment.event_id];
                if let Some(doubt) = self.faults.judged(index, acquisition) {
                    self.requests[index].doubt.get_or_insert(doubt);
                }
                return;
            }
            EventBody::Acknowledgement(event) => {
                request.steps.acknowledged |= event.phase == AcknowledgementPhase::Completed;
                let times = [event.high_started_ns, event.high_completed_ns];
                if *request.acknowledged_ns.get_or_insert(times) != times {
                    let what = "has another time of the acknowledgement than a line before it";
                    self.contradicts(line, &what, problems);
                }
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
            acknowledged_ns: None,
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

    /// Notes a line that contradicts others about more than one recording. Any of
    /// them can be the wrong one.
    fn contradicts(&mut self, line: u64, what: &impl fmt::Display, problems: &mut Problems) {
        self.faults
            .doubt_everything(format!("line {line} of the log {what}"));
        problems.error(format!("Line {line} of the log {what}"));
    }

    fn settings(&mut self, line: u64, revision: u64, body: &EventBody, problems: &mut Problems) {
        let tells_settings = matches!(
            body,
            EventBody::Startup(_) | EventBody::ConfigurationApplied(_)
        );
        if tells_settings
            && self.settings.revision(revision).is_none()
            && self.held_bytes > self.max_held_bytes
        {
            self.lines_left_out += 1;
            return;
        }
        let held = self.settings.held_bytes();
        let agrees = self.settings.observe(revision, body);
        self.held_bytes = self.held_bytes + self.settings.held_bytes() - held;
        if !agrees {
            let what =
                "has other settings or cameras than an earlier line, or gives one of them twice";
            self.contradicts(line, &what, problems);
        }
    }

    /// Every line has the settings revision and the cameras of the session.
    fn compare_names(&mut self, line: u64, record: &Record, problems: &mut Problems) {
        self.settings.mention(line, record.configuration_revision);
        if let Some(camera) = self.settings.stranger(&record.fields) {
            let what = format!(
                "names camera {}, which the settings do not have",
                shortened(camera.to_owned())
            );
            self.contradicts(line, &what, problems);
        }
    }

    /// Takes the path of the file with the settings of a revision.
    fn saved(&mut self, line: u64, revision: u64, path: &str, problems: &mut Problems) {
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
            let what = format!(
                "says that {name} has the settings of revision {revision}, but an earlier line \
                 says {first}"
            );
            self.contradicts(line, &what, problems);
        }
    }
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
