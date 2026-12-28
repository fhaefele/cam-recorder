//! What the log of a session says, read line by line.

use crate::{
    Excerpt, Incidents, Tally,
    acknowledgement::{LoggedPulse, LoggedRoute},
    clock::{Position, SinceStart},
    conflicts::{is_about_counts, is_about_one_recording, only_lacks_line},
    counters::{self, Moment, Named},
    excerpt::LoggedText,
    faults::{self, Doubt, Faults, Place, Receipt},
    harmless::Meaning,
    incidents::Described,
    logged_settings::LoggedSettings,
    problems::{Problems, shortened},
    timing::Totals,
};
use cam_recorder_events::{
    AcquisitionStopped, Conflict, Decision, Decoded, EventBody, EventId, FaultEvidence, FrameLoss,
    HostNanos, LineProblem, LogReader, PerCamera, Record, RecordingResult, Request, RequestRoute,
    SegmentRef, SessionEnd, ShutdownComplete, UnknownEnd, Validity, recording_name,
};
use cam_recorder_recording::stored_text::{MAX_ATTRIBUTE_BYTES, MAX_CAUSE_BYTES};
use std::{
    collections::{BTreeMap, HashMap},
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
    /// The route that the last `acknowledgement-startup` told, with its acquisition.
    announced: Option<(NonZeroU64, LoggedRoute)>,
    /// The revision that each settings file must hold, by the name of the file.
    pub(crate) saved_settings: BTreeMap<String, u64>,
    pub(crate) incidents: Incidents,
    pub(crate) faults: Faults,
    pub(crate) named: Named,
    pub(crate) events: BTreeMap<&'static str, u64>,
    pub(crate) unknown_events: Tally,
    pub(crate) unreadable_lines: u64,
    pub(crate) first_ns: Option<HostNanos>,
    pub(crate) last_ns: Option<HostNanos>,
    pub(crate) shutdown: Option<ShutdownComplete>,
    pub(crate) end: SessionEnd,
    /// The first line that contradicts others about more than one recording.
    pub(crate) contradiction: Option<u64>,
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
    pub(crate) segment: SegmentRef,
    /// What all events together prove.
    pub(crate) result: Option<RecordingResult>,
    /// What the line says that tells that it was stored. Another line can speak
    /// against it.
    pub(crate) called_valid: Option<bool>,
    /// Nothing if the line that accepts it is missing.
    pub(crate) acceptance: Option<Acceptance>,
    /// Why the recording was not stored, or not as valid.
    pub(crate) cause: Option<LoggedText>,
    /// The images that were captured, by serial number.
    pub(crate) frame_counts: Option<PerCamera<u64>>,
    pub(crate) uncompressed_bytes: Option<u64>,
    pub(crate) pulse: LoggedPulse,
    /// First indication that the capture ended, for cached snapshots.
    ended: Option<Moment>,
    /// Nothing until capture-complete or segment-incomplete itself.
    pub(crate) receipt: Option<Receipt>,
    /// Other counters that were still pending at a rise caught up
    /// before the writer reported success.
    pub(crate) settled_by_publication: bool,
    pub(crate) doubt: Option<Doubt>,
    pub(crate) conflict: Option<LoggedConflict>,
}

#[derive(Debug)]
pub(crate) struct Acceptance {
    pub(crate) source: Excerpt,
    pub(crate) configured_input: LoggedText,
    pub(crate) detected_ns: HostNanos,
    pub(crate) decided_ns: HostNanos,
    pub(crate) committed_ns: HostNanos,
    /// Nothing if the line that announced it cannot be read.
    pub(crate) route: Option<LoggedRoute>,
}

/// The first line about a recording that contradicts the ones before it.
#[derive(Debug)]
pub(crate) struct LoggedConflict {
    pub(crate) line: u64,
    /// The end of a sentence about the line.
    pub(crate) what: String,
    /// The line needs another one before it that is missing. It says nothing
    /// that another line denies.
    pub(crate) only_lacks_line: bool,
}

impl LoggedRequest {
    pub(crate) fn id(&self) -> &EventId {
        &self.segment.event_id
    }

    /// Takes what a line says about the recording. Returns whether it agrees about
    /// the acknowledgement.
    fn take(&mut self, line: u64, body: &EventBody) -> bool {
        let counts = match body {
            EventBody::CaptureComplete(complete) => Some(&complete.frame_counts),
            EventBody::SegmentIncomplete(incomplete) => Some(&incomplete.frame_counts),
            _ => None,
        };
        if let Some(counts) = counts.and_then(plausible) {
            let first = self.frame_counts.get_or_insert_with(|| counts.clone());
            if *first != counts {
                let what = "has other frame counts than a line before it";
                self.disagrees(line, &what, false);
            }
        }
        match body {
            EventBody::WriterComplete(complete) => {
                self.called_valid = Some(complete.validity == Validity::Valid);
                self.cause = match &complete.validity {
                    Validity::Valid => None,
                    Validity::Invalid { cause } => Some(LoggedText::whole(cause)),
                };
                self.uncompressed_bytes = Some(complete.uncompressed_bytes);
            }
            EventBody::WriterFailure(failure) => {
                self.cause = Some(LoggedText::whole(&failure.error));
            }
            EventBody::SegmentIncomplete(incomplete) => {
                let cause = &incomplete.failure_cause;
                self.cause = Some(LoggedText::with_limit(cause, MAX_CAUSE_BYTES));
            }
            EventBody::Acknowledgement(event) => return self.pulse.take(event),
            _ => {}
        }
        true
    }

    /// About how much memory it takes, with the entries that find it.
    fn held_bytes(&self) -> usize {
        let acceptance = self.acceptance.as_ref().map_or(0, |acceptance| {
            acceptance.source.held_bytes()
                + acceptance.configured_input.held_bytes()
                + acceptance.route.as_ref().map_or(0, LoggedRoute::held_bytes)
        });
        let cameras = self.frame_counts.iter().flatten();
        let counts = cameras.map(|(camera, _)| camera.len() + 2 * size_of::<(String, u64)>());
        3 * self.id().as_str().len()
            + 2 * size_of::<Self>()
            + acceptance
            + self.cause.as_ref().map_or(0, LoggedText::held_bytes)
            + counts.sum::<usize>()
    }

    fn disagrees(&mut self, line: u64, what: &impl fmt::Display, only_lacks_line: bool) {
        self.conflict.get_or_insert_with(|| LoggedConflict {
            line,
            what: what.to_string(),
            only_lacks_line,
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
        while let Some(entry) = reader.next() {
            let problem = match entry.content {
                Ok(record) => {
                    history.observe(entry.line, &record, problems);
                    if let Some(conflict) = reader.conflict() {
                        history.conflicts(entry.line, &record, conflict, problems);
                    }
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
        history.faults.finish();
        if history.faults.acquisitions_omitted {
            problems.warning("The log has more acquisitions than can be compared");
        }
        history.end = reader.session_end();
        for (path, result) in reader.recordings() {
            let id = EventId::new(path).ok();
            if let Some(&index) = id.and_then(|id| history.by_id.get(&id)) {
                history.requests[index].result = result;
            }
        }
        if let Some(trouble) = reader.reported_trouble() {
            problems.warning(format!("The session was no success: {trouble}"));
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
            announced: None,
            saved_settings: BTreeMap::new(),
            incidents: Incidents::default(),
            faults: Faults::default(),
            named: Named::default(),
            events: BTreeMap::new(),
            unknown_events: Tally::default(),
            unreadable_lines: 0,
            first_ns: None,
            last_ns: None,
            shutdown: None,
            end: SessionEnd::Unknown(UnknownEnd::NotRead),
            contradiction: None,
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
        matches!(self.end, SessionEnd::Stopped(_))
            && self.lines_left_out == 0
            && !self.faults.acquisitions_omitted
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
        if self.settings.may_have_restarted() {
            self.faults.restarted(record);
        }
        self.faults(at, record, body, problems);
        let revision = record.configuration_revision;
        self.settings(line, revision, body, problems);
        self.compare_names(line, record, problems);
        match body {
            EventBody::AcknowledgementStartup(route) => {
                self.announced = Some((record.acquisition_index, LoggedRoute::new(Some(route))));
            }
            EventBody::Request(request) => {
                self.request(line, record.acquisition_index, request, problems);
            }
            EventBody::Startup(startup) => {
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
                    self.capture_ended(record, segment, body);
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
        let affected = self.faults.happened(at, record, body);
        self.doubt(affected);
        match body {
            EventBody::FrameLoss(FrameLoss::Observed(loss)) => {
                let camera = std::slice::from_ref(&loss.camera_id);
                self.faults.lost_frame(record.acquisition_index, camera);
                self.faults.blame(record, Place::Here, camera);
            }
            EventBody::IntegrityCounters(reading) => {
                self.named.add_reading(reading);
                self.faults.read(record, reading);
            }
            EventBody::AcquisitionStopped(stopped) => {
                self.named.add(stopped.observed_counts.keys());
            }
            EventBody::WriterComplete(written) => {
                let segment = &written.segment;
                let acquisition = segment.capture_acquisition_index;
                if let Some(&index) = self.by_id.get(&segment.event_id)
                    && let request = &mut self.requests[index]
                    && request.called_valid.is_none()
                    && request.segment == *segment
                    // A writer can outlive a recovery. Only counters of
                    // the original capture may confirm its publication.
                    && acquisition <= record.acquisition_index
                    && segment.configuration_revision == record.configuration_revision
                    && let Some(receipt @ Receipt::At(received)) = request.receipt
                    && self
                        .faults
                        .unsettled(acquisition, receipt)
                        .is_some()
                    && let Some(cameras) = self.settings.cameras()
                {
                    request.settled_by_publication = self
                        .faults
                        .covered_until(acquisition, cameras, record.monotonic_ns)
                        .is_some_and(|sample| received < sample);
                }
            }
            EventBody::CameraTiming(event) => {
                let cameras = event.cameras.iter();
                let totals = cameras.map(|(camera, timing)| (camera, Totals::of(timing)));
                self.go_on(at.line, record.acquisition_index, totals, problems);
            }
            // The cameras delivered at least these images until now.
            EventBody::CaptureComplete(event) => {
                let acquisition = event.segment.capture_acquisition_index;
                for (camera, images) in &event.frame_counts {
                    let images = Totals::of_frames(*images);
                    self.faults.go_on(acquisition, camera, images);
                }
            }
            _ => {}
        }
        // Values about a recording can wait in a queue behind newer ones.
        let is_fault = matches!(body, EventBody::IntegrityFault(_));
        let end = body.segment().filter(|_| !is_fault).map(|segment| {
            let recording = self.by_id.get(&segment.event_id);
            let end = recording.and_then(|&index| self.requests[index].ended);
            (segment.capture_acquisition_index, end.unwrap_or_default())
        });
        let coverage = self
            .settings
            .cameras()
            .filter(|_| is_fault)
            .and_then(|cameras| {
                self.faults
                    .covered_until(record.acquisition_index, cameras, record.monotonic_ns)
            });
        for told in counters::told_by(body) {
            if !is_fault {
                self.named.add(told.whole_cameras());
            }
            for &(camera, values) in &told.cameras {
                let faults = &mut self.faults;
                let (unexplained, affected) =
                    faults.tell(at, record, (camera, values), &told, end, coverage);
                for found in unexplained {
                    problems.warning(format!("Line {} of the log has {found}", at.line));
                }
                self.doubt(affected);
            }
        }
        for (fault, place) in faults::in_event(body) {
            if let FaultEvidence::Transport(fault) = &fault.evidence
                && let Some(counter) = counters::wrong_increment(fault)
            {
                let what = format!("gives another increment of {counter} than its values show");
                self.contradicts(at.line, &what, problems);
            }
            let skips = self
                .settings
                .corroborated_skips(record.configuration_revision, &fault.evidence);
            let is_new = self.faults.observe(at, record, fault, place, skips);
            let described = Described::of(&fault.evidence, skips.cameras);
            self.faults.blame(record, place, &described.cameras);
            let is_repeated = !is_new && place != Place::Here;
            if !is_repeated {
                self.incidents
                    .fault(at.line, record, body, fault, described);
            }
        }
        if let EventBody::AcquisitionStopped(stopped) = body {
            self.compare_totals(at.line, record.acquisition_index, stopped, problems);
        }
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
        let counts = stopped.observed_counts.iter();
        let counts = counts.map(|(camera, count)| (camera, Totals::of_frames(*count)));
        let timings = timings.iter();
        let timings = timings.map(|(camera, timing)| (camera, Totals::of(timing)));
        self.go_on(line, acquisition, counts.chain(timings), problems);
        let losses = stopped.observation_losses;
        if !self.faults.tell_losses(acquisition, losses) {
            let what = "counts lost frames of a camera, but no line tells of them";
            self.contradicts(line, &what, problems);
        }
    }

    /// Takes what a line counts of each camera since its start.
    fn go_on<'a>(
        &mut self,
        line: u64,
        acquisition: NonZeroU64,
        totals: impl Iterator<Item = (&'a String, Totals)>,
        problems: &mut Problems,
    ) {
        let mut all_rose = true;
        for (camera, now) in totals {
            all_rose &= self.faults.go_on(acquisition, camera, now);
        }
        if !all_rose {
            let what = "counts less of a camera than a line before it";
            self.contradicts(line, &what, problems);
        }
    }

    fn doubt(&mut self, recordings: Vec<(usize, Doubt)>) {
        for (index, doubt) in recordings {
            self.requests[index].doubt.get_or_insert(doubt);
        }
    }

    fn request(
        &mut self,
        line: u64,
        acquisition: NonZeroU64,
        request: &Request,
        problems: &mut Problems,
    ) {
        self.sources.add(request.source.as_str());
        let (segment, committed_ns) = match &request.decision {
            Decision::Rejected { reason, .. } => return self.rejected.add(reason.as_str()),
            Decision::Accepted {
                segment,
                boundary_committed_ns,
            } => (segment, *boundary_committed_ns),
        };
        let announced = self.announced.as_ref();
        let route = match &request.route {
            RequestRoute::Changed(route) => Some(LoggedRoute::new(route.as_ref())),
            RequestRoute::AsAnnounced => announced
                .filter(|(index, _)| *index == acquisition)
                .map(|(_, route)| route.clone()),
        };
        if route.is_none() && self.unreadable_lines == 0 {
            let what = "refers to an acknowledgement route that no line before it tells";
            self.contradicts(line, &what, problems);
        }
        let Some(accepted) = self.about(line, segment) else {
            return;
        };
        if accepted.acceptance.is_some() {
            // Nothing is taken from a second acceptance.
            return;
        }
        let acceptance = Acceptance {
            source: Excerpt::new(request.source.as_str()),
            configured_input: LoggedText::with_limit(
                &request.configured_input,
                MAX_ATTRIBUTE_BYTES,
            ),
            detected_ns: request.detected_ns,
            decided_ns: request.decision_timestamp_ns,
            committed_ns,
            route,
        };
        let before = accepted.held_bytes();
        accepted.acceptance = Some(acceptance);
        self.held_bytes += accepted.held_bytes() - before;
    }

    fn recording(
        &mut self,
        line: u64,
        segment: &SegmentRef,
        body: &EventBody,
        problems: &mut Problems,
    ) {
        let Some(request) = self.about(line, segment) else {
            return;
        };
        let before = request.held_bytes();
        let agrees = request.take(line, body);
        let held = request.held_bytes();
        self.held_bytes = self.held_bytes + held - before;
        if !agrees {
            let what = "tells another acknowledgement than a line before it";
            self.contradicts(line, &what, problems);
        }
    }

    /// The summary and capture-complete can come in either order. The
    /// first bounds snapshots, but only capture-complete dates the image.
    fn capture_ended(&mut self, record: &Record, segment: &SegmentRef, body: &EventBody) {
        let has_ended = matches!(
            body,
            EventBody::CaptureComplete(_)
                | EventBody::SegmentIncomplete(_)
                | EventBody::FrameLoss(FrameLoss::SegmentSummary(_))
        );
        // It has no entry if there was no room.
        let index = self.by_id.get(&segment.event_id).filter(|_| has_ended);
        if let Some(&index) = index
            && let request = &mut self.requests[index]
            && request.receipt.is_none()
        {
            let acquisition = request.segment.capture_acquisition_index;
            request
                .ended
                .get_or_insert_with(|| self.faults.snapshot(acquisition, record.monotonic_ns));
            if matches!(body, EventBody::FrameLoss(_)) {
                return;
            }
            let receipt = if let EventBody::CaptureComplete(complete) = body
                && let Some(received) = complete.last_received_ns
            {
                if complete.segment == request.segment
                    && acquisition == record.acquisition_index
                    && segment.configuration_revision == record.configuration_revision
                    // Admission precedes the boundary search. The camera
                    // can receive the next group before the session commits.
                    && request
                        .acceptance
                        .as_ref()
                        .is_some_and(|accepted| accepted.decided_ns < received)
                    && received < record.monotonic_ns
                {
                    Receipt::At(received)
                } else {
                    Receipt::Invalid
                }
            } else {
                Receipt::Legacy
            };
            let doubt = self
                .faults
                .ended(index, acquisition, record.monotonic_ns, receipt);
            request.receipt = Some(receipt);
            request.doubt = request.doubt.or(doubt);
        }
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
        let index = self.requests.len();
        let request = LoggedRequest {
            line,
            segment: segment.clone(),
            result: None,
            called_valid: None,
            acceptance: None,
            cause: None,
            frame_counts: None,
            uncompressed_bytes: None,
            pulse: LoggedPulse::default(),
            ended: None,
            receipt: None,
            settled_by_publication: false,
            doubt: None,
            conflict: None,
        };
        self.held_bytes += request.held_bytes();
        self.requests.push(request);
        // Two requests can never have one file.
        if let Some(name) = recording_name(id) {
            self.by_name.entry(name.into()).or_insert(index);
        }
        self.by_id.insert(id.clone(), index);
        self.requests.last_mut()
    }

    /// Takes what a line contradicts by the rules that also `record` follows.
    fn conflicts(
        &mut self,
        line: u64,
        record: &Record,
        conflict: Conflict,
        problems: &mut Problems,
    ) {
        let only_lacks_line = only_lacks_line(conflict, self.unreadable_lines > 0);
        let segment = match &record.body {
            Decoded::Event(body) => body.segment(),
            _ => None,
        };
        let is_explained = only_lacks_line
            || is_about_counts(conflict) && self.requests.iter().any(|one| one.conflict.is_some());
        let recording = segment.filter(|_| is_about_one_recording(conflict));
        if let Some(segment) = recording {
            // It has no entry if there was no room.
            if let Some(&index) = self.by_id.get(&segment.event_id) {
                self.requests[index].disagrees(line, &conflict, only_lacks_line);
            }
        } else if !is_explained && self.contradiction.is_none() {
            // The lines after the first one often repeat it.
            self.contradiction = Some(line);
            self.contradicts(line, &conflict, problems);
        }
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
            && self.held_bytes > self.max_held_bytes
            && !self.settings.are_known(revision, body)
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

    /// Every line has the cameras of the session.
    fn compare_names(&mut self, line: u64, record: &Record, problems: &mut Problems) {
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
