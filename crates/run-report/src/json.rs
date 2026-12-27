//! The JSON report. Its keys are read by scripts, so they only change together
//! with `report_format_version`. Version 1 of a report about a session is the one
//! of the earlier recorder. The report about a single file has its own versions.
//! Every key is always there, with nothing or zero if it has no value. Only a
//! recording that cannot be read lacks the keys for its content.

use crate::{
    Condition, Excerpt, Facts, Incident, Omitted, OtherRole, Outcome, RecordingReport,
    RequestReport, RequestState, RunReport, SettingsState, Tally, accounting::FileRole,
    logged_settings::SettingsRevision, tally::OTHERS,
};
use cam_recorder_events::{RecordingResult, SessionEnd, ShutdownComplete};
use cam_recorder_recording::report;
use serde::{Serialize, Serializer, ser::SerializeMap};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) fn document(report: &RunReport, command: &impl Serialize) -> String {
    report::document(&Document::new(report, command))
}

#[derive(Serialize)]
struct Document<'a, C> {
    report_format_version: u32,
    kind: &'static str,
    /// All paths are nothing if they are no Unicode, because no text can open
    /// such a file.
    path: Option<&'a str>,
    outcome: Outcome,
    /// See [`RunReport::has_errors`]. It does not follow from the outcome.
    has_errors: bool,
    /// Something in the directory changed while the report was made.
    changed_during_inspection: bool,
    summary: Summary<'a>,
    requests: Vec<Request<'a>>,
    /// Every file with the name of a recording.
    artifacts: Vec<Artifact<'a>>,
    /// Every other entry of the directory.
    other_files: Vec<Other<'a>>,
    runtime: Runtime<'a>,
    errors: &'a [String],
    warnings: &'a [String],
    errors_omitted: u64,
    warnings_omitted: u64,
    metadata_only: bool,
    #[serde(flatten)]
    command: &'a C,
}

fn path_of(report: &RunReport, name: &str) -> Option<String> {
    let path = report.path.join(name);
    path.into_os_string().into_string().ok()
}

impl<'a, C> Document<'a, C> {
    fn new(report: &'a RunReport, command: &'a C) -> Self {
        let requests = report.requests.iter().enumerate();
        Self {
            report_format_version: 2,
            kind: "session",
            path: report.path.to_str(),
            outcome: report.outcome(),
            has_errors: report.has_errors(),
            changed_during_inspection: report.changed,
            summary: Summary::new(report),
            requests: requests
                .map(|(index, request)| Request::new(report, index, request))
                .collect(),
            artifacts: report
                .recordings
                .iter()
                .map(|file| Artifact::new(report, file))
                .collect(),
            other_files: report
                .other_files
                .iter()
                .map(|file| Other::new(report, file))
                .collect(),
            runtime: Runtime::new(report),
            errors: &report.problems.errors.kept,
            warnings: &report.problems.warnings.kept,
            errors_omitted: report.problems.errors.omitted,
            warnings_omitted: report.problems.warnings.omitted,
            metadata_only: true,
            command,
        }
    }
}

/// Counts of files and requests. A hard link counts as a file of its own only
/// in `discovered_artifact_count`.
#[derive(Serialize)]
struct Summary<'a> {
    accepted_count: u64,
    rejected_count: u64,
    /// The accepted requests by their state. All states are there.
    request_states: BTreeMap<&'static str, u64>,
    /// The outcome is not unknown. Otherwise the log can lack a fault of a
    /// recording that is called valid, or not every file is known.
    request_states_final: bool,
    discovered_artifact_count: u64,
    artifact_count: u64,
    aliases_count: u64,
    uninspected_artifact_count: u64,
    /// Whether the names of all files are known.
    artifact_list_complete: bool,
    /// Files that cannot be read as a recording or that have errors.
    inspection_error_count: u64,
    /// The words that the files themselves say, whether or not they are right.
    publication_counts: Tally,
    capture_complete_count: u64,
    /// What the files say of themselves. A recording that this report calls
    /// doubtful is among the valid ones here, see `request_states`.
    valid_count: u64,
    invalid_count: u64,
    /// Files that do not say it, or that cannot be read.
    validity_unavailable_count: u64,
    stored_frame_count: u64,
    stored_frame_count_complete: bool,
    total_size_bytes: u64,
    hardware_ids: BTreeSet<&'a str>,
}

/// The numbers in damaged files can be anything.
/// Returns the largest number instead of a larger sum, and whether it is right.
fn total(mut numbers: impl Iterator<Item = u64>) -> (u64, bool) {
    let sum = numbers.try_fold(0_u64, |sum, number| sum.checked_add(number));
    (sum.unwrap_or(u64::MAX), sum.is_some())
}

impl<'a> Summary<'a> {
    fn new(report: &'a RunReport) -> Self {
        let is_first = |file: &&RecordingReport| file.same_as.is_none();
        let files: Vec<_> = report.recordings.iter().filter(is_first).collect();
        let facts = || files.iter().filter_map(|file| file.condition.facts());
        let count = |holds: &dyn Fn(&RecordingReport) -> bool| {
            files.iter().filter(|file| holds(file)).count() as u64
        };
        let says_valid = |file: &RecordingReport| file.condition.facts()?.valid;
        let mut publication_counts = Tally::default();
        for file in &files {
            let facts = file.condition.facts();
            let state = facts.and_then(|facts| facts.completion_state.as_ref());
            publication_counts.add(state.map_or("unavailable", Excerpt::as_str));
        }
        let frames = |file: &&RecordingReport| file.condition.facts()?.stored_frames();
        let (stored_frame_count, is_sum_right) = total(files.iter().filter_map(frames));
        Self {
            accepted_count: report.log.history.accepted(),
            rejected_count: report.rejected().total(),
            request_states: RequestState::ALL
                .map(|state| (state.as_str(), report.count(state)))
                .into(),
            request_states_final: report.outcome() != Outcome::Unknown,
            discovered_artifact_count: report.recordings.len() as u64,
            artifact_count: files.len() as u64,
            aliases_count: (report.recordings.len() - files.len()) as u64,
            uninspected_artifact_count: count(&|file| file.condition == Condition::NotInspected),
            artifact_list_complete: report.has_all_names,
            inspection_error_count: count(&|file| file.condition.problem().is_some()),
            publication_counts,
            capture_complete_count: facts()
                .filter(|facts| facts.capture_complete == Some(true))
                .count() as u64,
            valid_count: count(&|file| says_valid(file) == Some(true)),
            invalid_count: count(&|file| says_valid(file) == Some(false)),
            validity_unavailable_count: count(&|file| says_valid(file).is_none()),
            stored_frame_count,
            stored_frame_count_complete: is_sum_right
                && report.has_all_names
                && files.iter().all(|file| frames(file).is_some()),
            total_size_bytes: total(files.iter().filter_map(|file| file.bytes)).0,
            hardware_ids: report.stored_cameras(),
        }
    }
}

#[derive(Serialize)]
struct Request<'a> {
    event_id: &'a str,
    state: RequestState,
    reason: Option<&'a str>,
    /// The name of its file in the directory, which can differ from the reserved
    /// one.
    file: Option<&'a str>,
    path: Option<String>,
    /// Whether the line that accepts it was read.
    accepted: bool,
    /// The first line of the log about it.
    line: u64,
    source: Option<&'a Excerpt>,
    configured_input: Option<&'a Excerpt>,
    detected_ns: Option<u64>,
    capture_acquisition_index: u64,
    configuration_revision: u64,
    /// What follows from the lines about the recording. It is not `valid` if one of
    /// them speaks against it.
    logged_result: Option<&'static str>,
    logged_cause: Option<&'a Excerpt>,
}

impl<'a> Request<'a> {
    fn new(report: &'a RunReport, index: usize, request: &'a RequestReport) -> Self {
        let logged = &report.log.history.requests[index];
        let segment = &logged.segment;
        let acceptance = logged.acceptance.as_ref();
        let file = request.file.map(|file| &report.recordings[file]);
        Self {
            event_id: &request.event_id,
            state: request.state,
            reason: request.reason.as_deref(),
            file: file.map(|file| &*file.name),
            path: file
                .filter(|file| file.is_name_exact)
                .and_then(|file| path_of(report, &file.name)),
            accepted: acceptance.is_some(),
            line: logged.line,
            source: acceptance.map(|acceptance| &acceptance.source),
            configured_input: acceptance.map(|acceptance| &acceptance.configured_input.told),
            detected_ns: acceptance.map(|acceptance| acceptance.detected_ns.0),
            capture_acquisition_index: segment.capture_acquisition_index.get(),
            configuration_revision: segment.configuration_revision,
            logged_result: logged.result.map(|result| match result {
                RecordingResult::Unproven => "unproven",
                RecordingResult::Valid => "valid",
                RecordingResult::Invalid => "invalid",
                RecordingResult::Incomplete => "incomplete",
                RecordingResult::Failed => "failed",
            }),
            logged_cause: logged.cause.as_ref().map(|cause| &cause.told),
        }
    }
}

#[derive(Serialize)]
struct Artifact<'a> {
    name: &'a str,
    path: Option<String>,
    size_bytes: Option<u64>,
    role: &'static str,
    /// The request that the role refers to.
    event_id: Option<&'a str>,
    /// The file that has this one as a second name.
    second_name_of: Option<&'a str>,
    condition: &'static str,
    problem: Option<String>,
    #[serde(flatten)]
    facts: Option<StoredFacts<'a>>,
}

#[derive(Serialize)]
struct StoredFacts<'a> {
    published: bool,
    recording: RecordingFacts<'a>,
    configuration: Configuration<'a>,
    cameras: Vec<Camera<'a>>,
    camera_list_complete: bool,
    error_count: u64,
    warning_count: u64,
}

/// What the file says, whether or not it is right.
#[derive(Serialize)]
struct RecordingFacts<'a> {
    event_id: Option<&'a Excerpt>,
    completion_state: Option<&'a Excerpt>,
    capture_complete: Option<bool>,
    valid: Option<bool>,
    failure_cause: Option<&'a Excerpt>,
}

#[derive(Serialize)]
struct Configuration<'a> {
    configuration_revision: Option<i128>,
    configuration_sha256: Option<&'a Excerpt>,
    requested_configuration_sha256: Option<&'a Excerpt>,
    fps: Option<f64>,
    pre_trigger_frames: Option<u64>,
    post_trigger_frames: Option<u64>,
}

#[derive(Serialize)]
struct Camera<'a> {
    hardware_id: Option<&'a str>,
    frame_count: Option<u64>,
}

impl<'a> Artifact<'a> {
    fn new(report: &'a RunReport, file: &'a RecordingReport) -> Self {
        let request = match file.role {
            FileRole::OfRequest(request) | FileRole::Extra(request) => Some(request),
            _ => None,
        };
        Self {
            name: &file.name,
            path: file
                .is_name_exact
                .then(|| path_of(report, &file.name))
                .flatten(),
            size_bytes: file.bytes,
            role: file.role.as_str(),
            event_id: request.map(|request| &*report.requests[request].event_id),
            second_name_of: file.same_as.map(|first| &*report.recordings[first].name),
            condition: match &file.condition {
                Condition::Read(facts) if facts.error_count > 0 => "damaged",
                Condition::Read(_) => "readable",
                Condition::Damaged(_) => "damaged",
                Condition::Unsupported(_) => "unsupported",
                Condition::Unreadable(_) => "unreadable",
                Condition::Vanished => "vanished",
                Condition::NotInspected => "not-inspected",
            },
            problem: file.condition.problem(),
            facts: file.condition.facts().map(StoredFacts::new),
        }
    }
}

impl<'a> StoredFacts<'a> {
    fn new(facts: &'a Facts) -> Self {
        let cameras = facts.cameras.iter().map(|camera| Camera {
            hardware_id: camera.hardware_id.as_deref(),
            frame_count: camera.images,
        });
        Self {
            published: facts.published,
            recording: RecordingFacts {
                event_id: facts.event_id.as_ref(),
                completion_state: facts.completion_state.as_ref(),
                capture_complete: facts.capture_complete,
                valid: facts.valid,
                failure_cause: facts.failure_cause.as_ref(),
            },
            configuration: Configuration {
                configuration_revision: facts.configuration_revision,
                configuration_sha256: facts.configuration_sha256.as_ref(),
                requested_configuration_sha256: facts.requested_configuration_sha256.as_ref(),
                fps: facts.frame_rate_hz,
                pre_trigger_frames: facts.window.map(|(pre, _)| pre),
                post_trigger_frames: facts.window.map(|(_, post)| post),
            },
            cameras: cameras.collect(),
            camera_list_complete: facts.camera_list_complete,
            error_count: facts.error_count,
            warning_count: facts.warning_count,
        }
    }
}

#[derive(Serialize)]
struct Other<'a> {
    name: &'a str,
    path: Option<String>,
    size_bytes: Option<u64>,
    role: &'static str,
    /// Of a settings file: whether it holds what the session applied.
    state: Option<&'static str>,
    configuration_revision: Option<u64>,
    problem: Option<&'a str>,
}

impl<'a> Other<'a> {
    fn new(report: &RunReport, file: &'a crate::OtherFile) -> Self {
        let settings = match &file.role {
            OtherRole::Settings(state) => Some(state),
            _ => None,
        };
        Self {
            name: &file.name,
            path: file
                .is_name_exact
                .then(|| path_of(report, &file.name))
                .flatten(),
            size_bytes: file.bytes,
            role: match &file.role {
                OtherRole::Log => "log",
                OtherRole::Settings(_) => "settings",
                OtherRole::UnfinishedSettings => "unfinished-settings",
                OtherRole::Foreign(_) => "foreign",
            },
            state: settings.map(SettingsState::as_str),
            configuration_revision: match settings {
                Some(SettingsState::AsApplied(revision) | SettingsState::Changed(revision)) => {
                    Some(*revision)
                }
                _ => None,
            },
            problem: match settings {
                Some(SettingsState::Unreadable(problem)) => Some(problem),
                _ => None,
            },
        }
    }
}

/// What the log says.
#[derive(Serialize)]
struct Runtime<'a> {
    path: Option<String>,
    available: bool,
    size_bytes: Option<u64>,
    /// The version of a log that was not read because of it.
    unsupported_event_version: Option<&'a str>,
    /// The log has one whole session and nothing in it contradicts the rest.
    session_end_known: bool,
    session_end_unknown_reason: Option<String>,
    shutdown_observed: bool,
    shutdown: Option<&'a ShutdownComplete>,
    invalid_lines: u64,
    event_count: u64,
    event_counts: &'a BTreeMap<&'static str, u64>,
    unknown_events: &'a Tally,
    first_monotonic_ns: Option<u64>,
    last_monotonic_ns: Option<u64>,
    /// The accepted requests and the others by the reason.
    request_decisions: BTreeMap<&'a str, u64>,
    request_sources: &'a Tally,
    configuration_revisions: Vec<Revision>,
    /// Kinds of faults and lost frames by the serial number of the camera.
    camera_faults: BTreeMap<&'a str, &'a Tally>,
    failures: Vec<Failure<'a>>,
    /// What is not in `failures`.
    failures_omitted: Vec<OmittedFailures<'a>>,
}

/// Problems with the same event, kind and cameras.
#[derive(Serialize)]
struct OmittedFailures<'a> {
    event: &'static str,
    kind: Option<&'a str>,
    camera_ids: &'a [String],
    count: u64,
    /// Repeated ones were not recognised, so it is only an upper limit.
    can_be_fewer: bool,
    last_line: u64,
    last_monotonic_ns: u64,
}

#[derive(Serialize)]
struct Revision {
    configuration_revision: u64,
    configuration_sha256: Option<Excerpt>,
    requested_configuration_sha256: Option<Excerpt>,
    fps: Option<f64>,
    pre_trigger_frames: Option<u64>,
    post_trigger_frames: Option<u64>,
}

/// One or more lines that tell of the same problem.
#[derive(Serialize)]
struct Failure<'a> {
    line: u64,
    monotonic_ns: u64,
    last_line: u64,
    last_monotonic_ns: u64,
    count: u64,
    acquisition_index: u64,
    event: &'static str,
    kind: Option<&'a str>,
    camera_ids: &'a [String],
    event_id: Option<&'a str>,
    message: &'a str,
}

impl<'a> Runtime<'a> {
    fn new(report: &'a RunReport) -> Self {
        let log = &report.log;
        let history = &log.history;
        let accepted = history.accepted();
        let mut request_decisions: BTreeMap<_, _> = history.rejected.iter().collect();
        if accepted > 0 {
            request_decisions.insert("accepted", accepted);
        }
        if history.rejected.others() > 0 {
            request_decisions.insert("others", history.rejected.others());
        }
        let revisions = history.settings.revisions();
        let revisions = revisions.map(|(revision, settings)| Revision::new(revision, settings));
        let version = history.other_version.as_ref();
        Self {
            path: path_of(report, crate::directory::LOG_NAME),
            available: log.absence.is_none(),
            size_bytes: log.state.as_ref().map(|state| state.bytes()),
            unsupported_event_version: version.map(|version| version.as_deref().unwrap_or("none")),
            session_end_known: matches!(history.end, SessionEnd::Stopped(_)),
            session_end_unknown_reason: match history.end {
                SessionEnd::Unknown(reason) if log.absence.is_none() => Some(reason.to_string()),
                _ => None,
            },
            shutdown_observed: history.shutdown.is_some(),
            shutdown: history.shutdown.as_ref(),
            invalid_lines: history.unreadable_lines,
            event_count: history.event_count(),
            event_counts: &history.events,
            unknown_events: &history.unknown_events,
            first_monotonic_ns: history.first_ns.map(|time| time.0),
            last_monotonic_ns: history.last_ns.map(|time| time.0),
            request_decisions,
            request_sources: &history.sources,
            configuration_revisions: revisions.collect(),
            camera_faults: history.incidents.by_camera().collect(),
            failures: history.incidents.iter().map(Failure::new).collect(),
            failures_omitted: history
                .incidents
                .omitted()
                .map(OmittedFailures::new)
                .collect(),
        }
    }
}

impl<'a> OmittedFailures<'a> {
    fn new(omitted: &'a Omitted) -> Self {
        Self {
            event: omitted.event,
            kind: omitted.kind.as_deref(),
            camera_ids: &omitted.cameras,
            count: omitted.count,
            can_be_fewer: omitted.can_be_fewer,
            last_line: omitted.last_line,
            last_monotonic_ns: omitted.last_time.0,
        }
    }
}

impl Revision {
    fn new(configuration_revision: u64, settings: &SettingsRevision) -> Self {
        Self {
            configuration_revision,
            configuration_sha256: settings.sha256.as_deref().map(Excerpt::new),
            requested_configuration_sha256: settings.requested_sha256.as_deref().map(Excerpt::new),
            fps: settings.frame_rate_hz,
            pre_trigger_frames: settings.pre_trigger_frames,
            post_trigger_frames: settings.post_trigger_frames,
        }
    }
}

impl<'a> Failure<'a> {
    fn new(incident: &'a Incident) -> Self {
        Self {
            line: incident.line,
            monotonic_ns: incident.time.0,
            last_line: incident.last_line,
            last_monotonic_ns: incident.last_time.0,
            count: incident.count,
            acquisition_index: incident.acquisition.get(),
            event: incident.event,
            kind: incident.kind.as_deref(),
            camera_ids: &incident.cameras,
            event_id: incident.recording.as_deref(),
            message: &incident.description,
        }
    }
}

impl Serialize for Outcome {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl Serialize for RequestState {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl Serialize for Excerpt {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl Serialize for Tally {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        for (word, count) in self.iter() {
            map.serialize_entry(word, &count)?;
        }
        if self.others() > 0 {
            map.serialize_entry(OTHERS, &self.others())?;
        }
        map.end()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_sum_that_is_too_large_is_called_wrong() {
        assert_eq!(super::total([3, 4].into_iter()), (7, true));
        assert_eq!(super::total([u64::MAX, 1].into_iter()), (u64::MAX, false));
    }
}
