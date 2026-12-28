//! Gives every request and every file of a run exactly one state.

use crate::{
    Condition, Excerpt, Facts,
    acknowledgement::StoredAcknowledgement,
    faults::Receipt,
    history::{History, LoggedConflict, LoggedRequest},
    logged_settings::SettingsRevision,
    problems::{Problems, Severity, shortened},
};
use cam_recorder_events::{HostNanos, PerCamera, RecordingResult, incomplete_path, recording_name};
use cam_recorder_recording::CompletionState;
use std::collections::{BTreeSet, HashMap};

/// What became of an accepted request, as far as log and files prove it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RequestState {
    /// The log and a published recording agree that nothing was lost, and no
    /// event speaks against it. Lines that are missing can still do so, so it
    /// only holds for certain if the [outcome](crate::Outcome) of the run is
    /// known.
    Valid,
    /// The log and a published recording agree that something was lost.
    Invalid,
    /// The log and a recording agree that the capture ended early.
    Incomplete,
    /// The log says that the recording could not be stored, and there is no
    /// published one. The reason names an unfinished file that is still there.
    Failed,
    /// There is no file for the request, and the log does not say why.
    Missing,
    /// The log only ends before the result, and there is no file yet. The recorder
    /// can still be at work.
    Pending,
    /// The log ends before the result. There is only an unfinished file.
    Unfinished,
    /// The log says that the recording was stored, but its file still has the
    /// name of an unfinished one.
    Unpublished,
    /// There is a recording, but the log has no result for it, says that storing
    /// it failed, or lacks an event that should prove the rest.
    Unconfirmed,
    /// The recording is there under a name that it was not stored with. An
    /// incomplete one can have the name of a finished one.
    Renamed,
    /// Another recording has the name of this one.
    Replaced,
    /// The file is damaged or contradicts itself.
    Damaged,
    /// The system did not let the file be read, or it is no regular file.
    Unreadable,
    /// The file is from a recorder version that this program does not read.
    Unsupported,
    /// The log contradicts itself or the file.
    Contradictory,
    /// The log and the file call the recording valid, but the log also tells of
    /// a fault, and nothing proves that it does not concern the recording.
    Doubtful,
}

/// What a file with the name of a recording is to the run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileRole {
    /// The recording that the state of this request is about, by its index.
    OfRequest(usize),
    /// A second name of another recording of this list, by its index.
    SecondName(usize),
    /// Another file for a request that already has one, by its index.
    Extra(usize),
    /// The whole log is known and says nothing about it.
    NotInLog,
    /// The log does not tell whether it belongs to the run.
    Unexplained,
}

impl RequestState {
    pub const ALL: [Self; 16] = [
        Self::Valid,
        Self::Invalid,
        Self::Incomplete,
        Self::Failed,
        Self::Missing,
        Self::Pending,
        Self::Unfinished,
        Self::Unpublished,
        Self::Unconfirmed,
        Self::Renamed,
        Self::Replaced,
        Self::Damaged,
        Self::Unreadable,
        Self::Unsupported,
        Self::Contradictory,
        Self::Doubtful,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Valid => "valid",
            Self::Invalid => "invalid",
            Self::Incomplete => "incomplete",
            Self::Failed => "failed",
            Self::Missing => "missing",
            Self::Pending => "pending",
            Self::Unfinished => "unfinished",
            Self::Unpublished => "unpublished",
            Self::Unconfirmed => "unconfirmed",
            Self::Renamed => "renamed",
            Self::Replaced => "replaced",
            Self::Damaged => "damaged",
            Self::Unreadable => "unreadable",
            Self::Unsupported => "unsupported",
            Self::Contradictory => "contradictory",
            Self::Doubtful => "doubtful",
        }
    }
}

impl FileRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OfRequest(_) => "recording",
            Self::SecondName(_) => "second-name",
            Self::Extra(_) => "extra",
            Self::NotInLog => "not-in-log",
            Self::Unexplained => "unexplained",
        }
    }
}

/// A file with the name of a recording.
pub(crate) struct Candidate {
    /// Nothing if it is not UTF-8. No request has such a name.
    pub(crate) name: Option<String>,
    pub(crate) shown_name: String,
    pub(crate) identity: Option<(u64, u64)>,
    /// A directory, a link or something else that is no file.
    pub(crate) is_obstacle: bool,
    pub(crate) condition: Condition,
}

pub(crate) struct Judged {
    pub(crate) state: RequestState,
    pub(crate) reason: Option<String>,
    pub(crate) file: Option<usize>,
}

pub(crate) struct Accounts {
    /// One for each request of the history.
    pub(crate) requests: Vec<Judged>,
    /// One for each file.
    pub(crate) files: Vec<FileRole>,
    /// For each file another one of them, if it is the same file and that name
    /// comes first.
    pub(crate) first_names: Vec<Option<usize>>,
}

/// Whether nothing else can be in the directory or in the log.
#[derive(Clone, Copy)]
pub(crate) struct Knowledge {
    /// The log has one whole session without a contradiction.
    pub(crate) log_is_whole: bool,
    /// The log is not damaged and only has no end yet.
    pub(crate) log_is_open: bool,
    /// All names in the directory are known.
    pub(crate) files_are_complete: bool,
    /// Something in the directory was changed while it was read.
    pub(crate) files_changed: bool,
}

pub(crate) fn account(
    history: &History,
    files: &[Candidate],
    changed_settings: &BTreeSet<u64>,
    known: Knowledge,
    problems: &mut Problems,
) -> Accounts {
    let mut roles: Vec<Option<FileRole>> = vec![None; files.len()];
    let by_name: HashMap<&str, usize> = files
        .iter()
        .enumerate()
        .filter(|(_, file)| file.condition != Condition::Vanished)
        .filter_map(|(index, file)| Some((file.name.as_deref()?, index)))
        .collect();
    // Files that say they belong to a request, whatever their names are.
    let mut by_request: HashMap<usize, Vec<usize>> = HashMap::new();
    for (index, file) in files.iter().enumerate() {
        let id = file
            .condition
            .facts()
            .and_then(|facts| facts.event_id.as_ref());
        if let Some(request) = id.and_then(|id| history.request_with_id(id)) {
            by_request.entry(request).or_default().push(index);
        }
    }

    // First every request takes the files with its own names.
    let mut own = Vec::with_capacity(history.requests.len());
    for (index, request) in history.requests.iter().enumerate() {
        let names = OwnFiles::find(history, index, request, files, &by_name);
        let chosen = names.chosen(request);
        if let Some(file) = chosen {
            roles[file] = Some(FileRole::OfRequest(index));
        }
        for other in names.all().filter(|&file| Some(file) != chosen) {
            roles[other] = Some(FileRole::Extra(index));
        }
        own.push(names);
    }
    // Then those that found none take one with another name, if nobody has it.
    let mut renamed = vec![None; history.requests.len()];
    for (index, names) in own.iter().enumerate() {
        if names.all().next().is_some() {
            continue;
        }
        let same = by_request.get(&index).into_iter().flatten();
        let mut free = same.filter(|&&file| roles[file].is_none());
        if let Some(&file) = free.next() {
            renamed[index] = Some(file);
            roles[file] = Some(FileRole::OfRequest(index));
        }
    }

    let requests = history.requests.iter().enumerate().map(|(index, request)| {
        let judge = Judge {
            history,
            request,
            files,
            changed_settings,
            known,
        };
        let judged = judge.judge(&own[index], renamed[index]);
        judge.report(&judged, problems);
        judged
    });
    let requests = requests.collect();
    let first_names = first_names(files, &roles);
    let files = finish_roles(files, roles, &first_names, &by_request, known, problems);
    Accounts {
        requests,
        files,
        first_names,
    }
}

/// The name that a request has comes before any other name of the same file.
fn first_names(files: &[Candidate], roles: &[Option<FileRole>]) -> Vec<Option<usize>> {
    let mut first = HashMap::new();
    for wanted in [true, false] {
        for (index, file) in files.iter().enumerate() {
            let has_request = matches!(roles[index], Some(FileRole::OfRequest(_)));
            if let Some(identity) = file.identity
                && has_request == wanted
            {
                first.entry(identity).or_insert(index);
            }
        }
    }
    let first = |file: &Candidate| first.get(&file.identity?).copied();
    let files = files.iter().enumerate();
    files
        .map(|(index, file)| first(file).filter(|&first| first != index))
        .collect()
}

fn finish_roles(
    files: &[Candidate],
    mut roles: Vec<Option<FileRole>>,
    first_names: &[Option<usize>],
    by_request: &HashMap<usize, Vec<usize>>,
    known: Knowledge,
    problems: &mut Problems,
) -> Vec<FileRole> {
    let copies: HashMap<usize, usize> = by_request
        .iter()
        .flat_map(|(&request, files)| files.iter().map(move |&file| (file, request)))
        .collect();
    for (index, file) in files.iter().enumerate() {
        let role = match (first_names[index], roles[index]) {
            (_, Some(FileRole::OfRequest(_))) => continue,
            (Some(first), _) => FileRole::SecondName(first),
            (_, Some(role)) => role,
            (_, None) => match copies.get(&index) {
                Some(&request) => FileRole::Extra(request),
                None if known.log_is_whole && file.condition != Condition::Vanished => {
                    FileRole::NotInLog
                }
                None => FileRole::Unexplained,
            },
        };
        roles[index] = Some(role);
        let name = &file.shown_name;
        let is_incomplete = |facts: &Facts| facts.is_state(CompletionState::Incomplete);
        let looks_finished =
            !has_unfinished_name(name) && file.condition.facts().is_some_and(is_incomplete);
        let (severity, sentence) = match role {
            FileRole::OfRequest(_) => continue,
            FileRole::SecondName(first) if looks_finished => (
                Severity::Error,
                format!(
                    "{name} is the name of a finished recording, but it is a second name of {}, \
                     which is incomplete",
                    files[first].shown_name
                ),
            ),
            FileRole::SecondName(first) => (
                Severity::Note,
                format!("{name} is a second name of {}", files[first].shown_name),
            ),
            FileRole::Extra(_) => (
                Severity::Error,
                format!("{name} is a second file for a request that already has one"),
            ),
            FileRole::NotInLog => (
                Severity::Error,
                format!("{name} is not in the log of this run"),
            ),
            FileRole::Unexplained if looks_finished => (
                Severity::Error,
                format!("{name} is the name of a finished recording, but the file is incomplete"),
            ),
            FileRole::Unexplained => (
                Severity::Warning,
                format!("The log does not tell whether {name} belongs to this run"),
            ),
        };
        problems.add(severity, sentence);
        if matches!(role, FileRole::SecondName(_)) {
            continue;
        }
        if let Some(problem) = file.condition.problem() {
            // The recorder can still be writing it.
            let is_open = !known.log_is_whole && has_unfinished_name(name);
            let severity = match file.condition {
                Condition::Vanished => Severity::Warning,
                _ if is_open => Severity::Warning,
                _ => Severity::Error,
            };
            problems.add(severity, format!("{name}: {problem}"));
        }
    }
    let roles = roles.into_iter();
    roles
        .map(|role| role.unwrap_or(FileRole::Unexplained))
        .collect()
}

/// The files with the two names that a request reserved.
struct OwnFiles {
    published: Option<usize>,
    unfinished: Option<usize>,
}

impl OwnFiles {
    fn find(
        history: &History,
        index: usize,
        request: &LoggedRequest,
        files: &[Candidate],
        by_name: &HashMap<&str, usize>,
    ) -> Self {
        let name = recording_name(request.id());
        // Of two requests with the same name only the first one has it.
        let name = name.filter(|name| history.request_named(name) == Some(index));
        let unfinished = incomplete_path(request.id());
        let unfinished = unfinished
            .rsplit_once('/')
            .map_or(&*unfinished, |(_, name)| name);
        Self {
            published: name.and_then(|name| by_name.get(name).copied()),
            // Something else at this place is no rest of the recording.
            unfinished: name
                .and_then(|_| by_name.get(unfinished).copied())
                .filter(|&file| !files[file].is_obstacle),
        }
    }

    fn all(&self) -> impl Iterator<Item = usize> {
        self.published.into_iter().chain(self.unfinished)
    }

    /// The file that the state of the request is about.
    fn chosen(&self, request: &LoggedRequest) -> Option<usize> {
        match request.result {
            Some(RecordingResult::Incomplete) => self.unfinished.or(self.published),
            _ => self.published.or(self.unfinished),
        }
    }
}

struct Judge<'a> {
    history: &'a History,
    request: &'a LoggedRequest,
    files: &'a [Candidate],
    /// The revisions whose settings file holds something else than the log.
    changed_settings: &'a BTreeSet<u64>,
    known: Knowledge,
}

impl Judge<'_> {
    fn judge(&self, own: &OwnFiles, renamed: Option<usize>) -> Judged {
        let file = own.chosen(self.request).or(renamed);
        let is_unfinished = file.is_some() && file == own.unfinished;
        let (state, reason) = match file {
            None => self.without_file(),
            Some(index) => {
                let file = &self.files[index];
                self.with_file(file, is_unfinished, renamed.is_some())
            }
        };
        let (state, reason) = match &self.request.conflict {
            Some(found) if hides(found, state) => {
                let state = if found.only_lacks_line {
                    RequestState::Unconfirmed
                } else {
                    RequestState::Contradictory
                };
                let reason = format!("line {} of the log {}", found.line, found.what);
                (state, Some(reason))
            }
            _ => (state, reason),
        };
        Judged {
            state,
            reason: reason.map(shortened),
            file,
        }
    }

    fn without_file(&self) -> (RequestState, Option<String>) {
        let result = self.request.result;
        let reason = match result {
            Some(RecordingResult::Failed) => {
                let cause = self.request.cause.as_ref();
                let cause = cause.map_or("the log gives no reason".into(), ToString::to_string);
                let files = if !self.known.files_are_complete {
                    "not all files of the directory are known"
                } else if self.known.files_changed {
                    "files changed while the report was made, so something of it can be left"
                } else {
                    "nothing of it is left"
                };
                return (RequestState::Failed, Some(format!("{cause}; {files}")));
            }
            _ if !self.known.files_are_complete => {
                "not all files of the directory are known, and this one is not among them"
            }
            Some(RecordingResult::Incomplete) => {
                "the log says that it was stored as incomplete, but there is no file"
            }
            Some(_) => "the log says that it was stored, but there is no file",
            None if self.known.log_is_whole => "the log has no result for it, and there is no file",
            None if self.known.log_is_open => {
                let reason = "the log ends before its result, and there is no file yet";
                return (RequestState::Pending, Some(reason.into()));
            }
            None => "the log is damaged, has no result for it, and there is no file",
        };
        (RequestState::Missing, Some(reason.into()))
    }

    fn with_file(
        &self,
        file: &Candidate,
        is_unfinished: bool,
        is_renamed: bool,
    ) -> (RequestState, Option<String>) {
        use RecordingResult::{Failed, Incomplete, Invalid, Unproven, Valid};
        let result = self.request.result;
        // An identity can be read from a file with other damage.
        let id = Excerpt::new(self.request.id().as_str());
        let stored_id = file
            .condition
            .facts()
            .and_then(|facts| facts.event_id.as_ref());
        if let Some(other) = stored_id.filter(|found| **found != id) {
            let reason = format!("the file belongs to {other}");
            return (RequestState::Replaced, Some(reason));
        }
        if is_unfinished && result != Some(Incomplete) {
            let (state, mut reason) = match result {
                None => (
                    RequestState::Unfinished,
                    "the log ends or is damaged before its result, and the file was not published"
                        .into(),
                ),
                Some(Failed) => (
                    RequestState::Failed,
                    self.request
                        .cause
                        .as_ref()
                        .map(ToString::to_string)
                        .unwrap_or_default(),
                ),
                Some(_) => (
                    RequestState::Unpublished,
                    "the log says that it was stored, but its file still has the name of an \
                     unfinished one"
                        .into(),
                ),
            };
            let name = &file.shown_name;
            reason += &match file.condition.problem() {
                Some(problem) => format!("; {name} is there, but cannot be read: {problem}"),
                None => format!("; {name} is there and can be read"),
            };
            return (state, Some(reason));
        }
        let facts = match &file.condition {
            Condition::Read(facts) => facts,
            Condition::Unsupported(problem) => {
                return (RequestState::Unsupported, Some(problem.clone()));
            }
            Condition::Damaged(problem) => return (RequestState::Damaged, Some(problem.clone())),
            other => return (RequestState::Unreadable, other.problem()),
        };
        if let Some(problem) = facts.problem() {
            return (RequestState::Damaged, Some(problem));
        }
        if is_renamed {
            let reason = format!("the file has the name {}", file.shown_name);
            return (RequestState::Renamed, Some(reason));
        }
        let differences = self.differences(facts);
        if !differences.is_empty() {
            return (RequestState::Contradictory, Some(differences.join("; ")));
        }
        if result == Some(Incomplete) && !is_unfinished {
            let reason = format!(
                "the recording is incomplete, but {} is the name of a finished one",
                file.shown_name
            );
            return (RequestState::Renamed, Some(reason));
        }
        let state = match result {
            Some(Valid) => return self.valid(facts),
            Some(Unproven | Invalid) if self.request.called_valid == Some(true) => {
                // What is missing or wrong is in another line.
                let reason = "the log calls it valid, but does not prove it";
                return match self.valid(facts) {
                    (RequestState::Valid, _) => (RequestState::Unconfirmed, Some(reason.into())),
                    doubtful => doubtful,
                };
            }
            Some(Unproven | Invalid) => RequestState::Invalid,
            Some(Incomplete) => RequestState::Incomplete,
            None => {
                let reason = "there is a published recording, but the log has no result for it";
                return (RequestState::Unconfirmed, Some(reason.into()));
            }
            Some(Failed) => {
                let cause = self.request.cause.as_ref();
                let cause = cause.map_or(String::new(), |cause| format!(": {cause}"));
                let reason = format!(
                    "there is a published recording, but the log says that storing it failed{cause}"
                );
                return (RequestState::Unconfirmed, Some(reason));
            }
        };
        (state, self.request.cause.as_ref().map(ToString::to_string))
    }

    /// The state if the log and the file call the recording valid.
    fn valid(&self, facts: &Facts) -> (RequestState, Option<String>) {
        let segment = &self.request.segment;
        let everywhere = self.history.faults.doubt(segment.capture_acquisition_index);
        let revision = segment.configuration_revision;
        let has_other_settings = self.changed_settings.contains(&revision);
        let other_settings = || {
            has_other_settings.then(|| {
                format!(
                    "the settings of revision {revision} are not the same in their file and in \
                     the log"
                )
            })
        };
        let doubt = everywhere
            .map(str::to_owned)
            .or_else(|| self.request.doubt.map(|doubt| doubt.to_string()))
            .or_else(other_settings)
            .or_else(|| match self.request.receipt {
                Receipt::Legacy => None,
                Receipt::Invalid => Some(
                    "the logged receipt time of the last image is invalid for this capture".into(),
                ),
                Receipt::At(received) if facts.last_received_ns != Some(received.0) => Some(
                    "the file does not confirm the logged receipt time of the last image".into(),
                ),
                Receipt::At(_) if self.request.settled_by_publication => None,
                Receipt::At(received) => self
                    .history
                    .faults
                    .unsettled(segment.capture_acquisition_index, received)
                    .map(|doubt| doubt.to_string()),
            });
        match doubt {
            Some(doubt) => (RequestState::Doubtful, Some(doubt)),
            None => (RequestState::Valid, None),
        }
    }

    /// Where the file and the log do not say the same. A fact that is missing
    /// in the file counts too, because then the file proves nothing.
    fn differences(&self, facts: &Facts) -> Vec<String> {
        let mut found = Differences(Vec::new());
        let segment = &self.request.segment;
        let id = Excerpt::new(segment.event_id.as_str());
        found.compare("event_id", facts.event_id.as_ref(), Some(&id));
        if let Some(acceptance) = &self.request.acceptance {
            let accepted = Excerpt::new("accepted");
            let time = |time: HostNanos| i128::from(time.0);
            found.compare("decision", facts.decision.as_ref(), Some(&accepted));
            let source = Some(&acceptance.source);
            found.compare("request_source", facts.request_source.as_ref(), source);
            let input = facts.configured_input.as_ref();
            let logged = acceptance.configured_input.as_in(input);
            found.compare("configured_input", input, Some(logged));
            for (what, stored, logged) in [
                (
                    "request_detected_ns",
                    facts.detected_ns,
                    acceptance.detected_ns,
                ),
                (
                    "decision_timestamp_ns",
                    facts.decided_ns,
                    acceptance.decided_ns,
                ),
                (
                    "boundary_committed_ns",
                    facts.committed_ns,
                    acceptance.committed_ns,
                ),
            ] {
                found.compare(what, stored.as_ref(), Some(&time(logged)));
            }
        }
        let revision = i128::from(segment.configuration_revision);
        let stored = facts.configuration_revision.as_ref();
        found.compare("configuration_revision", stored, Some(&revision));
        let revision = segment.configuration_revision;
        if let Some(settings) = self.history.settings.revision(revision) {
            self.compare_settings(facts, settings, &mut found);
        }
        if let Some(name) = &facts.output_filename {
            let reserved = recording_name(&segment.event_id);
            found.compare(
                "output_filename",
                Some(name),
                reserved.map(Excerpt::new).as_ref(),
            );
        }
        self.compare_acknowledgement(&facts.acknowledgement, &mut found);
        self.compare_result(facts, &mut found);
        found.0
    }

    fn compare_acknowledgement(&self, stored: &StoredAcknowledgement, found: &mut Differences) {
        let acceptance = self.request.acceptance.as_ref();
        if let Some(route) = acceptance.and_then(|one| one.route.as_ref()) {
            found.compare(
                "acknowledgement_route_startup_validated",
                stored.route_validated.as_ref(),
                Some(&route.validated),
            );
            found.compare(
                "acknowledgement_route_startup_json",
                stored.route_details.as_ref(),
                route.details.as_ref(),
            );
        }
        let pulse = &self.request.pulse;
        let high = pulse.high_ns.map(|times| times.map(Some));
        let low = pulse.end.as_ref().map(|end| end.low_ns);
        for (names, stored, logged) in [
            (["high_started", "high_completed"], &stored.high_ns, high),
            (["low_started", "low_completed"], &stored.low_ns, low),
        ] {
            let logged = logged.into_iter().flatten();
            for ((name, stored), logged) in names.iter().zip(stored).zip(logged) {
                let logged = logged.map(|time| i128::from(time.0));
                let what = format!("acknowledgement_{name}_ns");
                found.compare(&what, stored.as_ref(), logged.as_ref());
            }
        }
        if let Some(end) = &pulse.end {
            found.compare(
                "acknowledgement_failure",
                stored.has_failed.as_ref(),
                Some(&end.has_failed),
            );
        }
    }

    fn compare_settings(
        &self,
        facts: &Facts,
        settings: &SettingsRevision,
        found: &mut Differences,
    ) {
        for (what, stored, logged) in [
            (
                "configuration_sha256",
                &facts.configuration_sha256,
                &settings.sha256,
            ),
            (
                "requested_configuration_sha256",
                &facts.requested_configuration_sha256,
                &settings.requested_sha256,
            ),
        ] {
            let logged = logged.as_deref().map(Excerpt::new);
            if logged.is_some() {
                found.compare(what, stored.as_ref(), logged.as_ref());
            }
        }
        for (what, stored, logged) in [
            ("settings", facts.settings[0], settings.applied),
            ("requested settings", facts.settings[1], settings.requested),
        ] {
            if logged.is_some() && stored != logged {
                found.0.push(format!(
                    "the {what} are other ones in the file than in the log"
                ));
            }
        }
        if let Some(rate) = &settings.frame_rate_hz {
            let stored = facts.frame_rate_hz.as_ref();
            found.compare("frame_rate_hz", stored, Some(rate));
        }
        let logged = settings
            .pre_trigger_frames
            .zip(settings.post_trigger_frames);
        if logged.is_some() {
            let stored = facts.window.map(|(pre, post)| Window { pre, post });
            let logged = logged.map(|(pre, post)| Window { pre, post });
            found.compare("the window", stored.as_ref(), logged.as_ref());
        }
        if let Some(cameras) = self.history.settings.cameras() {
            let stored = facts.cameras.iter();
            let stored: Option<BTreeSet<_>> =
                stored.map(|camera| camera.hardware_id.clone()).collect();
            found.compare("the set of cameras", stored.as_ref(), Some(cameras));
        }
    }

    fn compare_result(&self, facts: &Facts, found: &mut Differences) {
        use RecordingResult::{Incomplete, Invalid, Unproven, Valid};
        let result = self.request.result;
        let is_incomplete = result == Some(Incomplete);
        let valid = match result {
            Some(Valid | Unproven | Invalid) => self.request.called_valid,
            Some(Incomplete) => Some(false),
            _ => None,
        };
        let expected = if is_incomplete {
            CompletionState::Incomplete
        } else {
            CompletionState::Complete
        };
        if !facts.is_state(expected) {
            let state = facts.completion_state.as_ref();
            let state = state.map_or("missing".into(), ToString::to_string);
            found
                .0
                .push(format!("completion_state is {state} in the file"));
        }
        if !is_incomplete && !facts.published {
            found.0.push("the file was not published".into());
        }
        found.compare(
            "capture_complete",
            facts.capture_complete.as_ref(),
            Some(&!is_incomplete),
        );
        if valid.is_some() {
            found.compare("valid", facts.valid.as_ref(), valid.as_ref());
            let cause = facts.failure_cause.as_ref();
            let logged = self.request.cause.as_ref();
            found.compare("failure_cause", cause, logged.map(|text| text.as_in(cause)));
        }
        if let Some(logged) = self.request.uncompressed_bytes {
            let stored = facts.uncompressed_bytes.as_ref();
            found.compare("uncompressed_bytes", stored, Some(&logged.into()));
        }
        if let Some(logged) = &self.request.frame_counts {
            let stored = facts.cameras.iter();
            let stored = stored.map(|camera| Some((camera.hardware_id.clone()?, camera.images?)));
            let stored: Option<_> = stored.collect();
            found.compare("frame_counts", stored.as_ref(), Some(logged));
        }
    }

    fn report(&self, judged: &Judged, problems: &mut Problems) {
        let severity = match judged.state {
            RequestState::Valid | RequestState::Invalid | RequestState::Incomplete => return,
            // The file can hold the only copy of the images.
            RequestState::Failed if judged.file.is_some() => Severity::Warning,
            // Nothing in the directory shows that it is not there.
            RequestState::Failed if self.known.files_are_complete && !self.known.files_changed => {
                Severity::Unmarked
            }
            RequestState::Failed => Severity::Warning,
            RequestState::Missing => {
                let was_stored = self.request.result.is_some();
                if was_stored && self.known.files_are_complete || self.known.log_is_whole {
                    Severity::Error
                } else {
                    Severity::Warning
                }
            }
            RequestState::Unfinished => {
                // The recorder can still be writing the file.
                if self.known.log_is_whole {
                    Severity::Error
                } else {
                    Severity::Warning
                }
            }
            RequestState::Unconfirmed => {
                // The recorder reports a failure if only the second name stayed.
                let has_failed = self.request.result == Some(RecordingResult::Failed);
                if self.known.log_is_whole && !has_failed {
                    Severity::Error
                } else {
                    Severity::Warning
                }
            }
            RequestState::Pending => Severity::Warning,
            RequestState::Doubtful => Severity::Unmarked,
            _ => Severity::Error,
        };
        let name = self.request.id().as_str();
        let name = name.rsplit_once('/').map_or(name, |(_, name)| name);
        let reason = judged.reason.as_deref().unwrap_or_default();
        let state = judged.state.as_str();
        problems.add(severity, format!("{name}: {state} - {reason}"));
    }
}

/// Whether a contradiction in the log says more about a recording than its
/// state. A state that calls it stored as the log says proves nothing then.
fn hides(found: &LoggedConflict, state: RequestState) -> bool {
    let is_proven = matches!(
        state,
        RequestState::Valid
            | RequestState::Invalid
            | RequestState::Incomplete
            | RequestState::Doubtful
    );
    let is_about_file = matches!(
        state,
        RequestState::Missing
            | RequestState::Replaced
            | RequestState::Damaged
            | RequestState::Unreadable
            | RequestState::Unsupported
    );
    is_proven || !found.only_lacks_line && !is_about_file
}

fn has_unfinished_name(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with(".incomplete.h5")
}

struct Differences(Vec<String>);

impl Differences {
    fn compare<T: PartialEq + Shown>(
        &mut self,
        what: &str,
        stored: Option<&T>,
        logged: Option<&T>,
    ) {
        if stored != logged {
            let shown = |value: Option<&T>| value.map_or("missing".into(), Shown::shown);
            self.0.push(format!(
                "{what} is {} in the file and {} in the log",
                shown(stored),
                shown(logged)
            ));
        }
    }
}

trait Shown {
    fn shown(&self) -> String;
}

macro_rules! shown_as_displayed {
    ($($type:ty),+) => {
        $(impl Shown for $type {
            fn shown(&self) -> String {
                self.to_string()
            }
        })+
    };
}

shown_as_displayed!(Excerpt, i128, u128, bool, f64);

#[derive(PartialEq)]
struct Window {
    pre: u64,
    post: u64,
}

impl Shown for Window {
    fn shown(&self) -> String {
        format!("{} frames before and {} after", self.pre, self.post)
    }
}

impl Shown for BTreeSet<String> {
    fn shown(&self) -> String {
        format!("{self:?}")
    }
}

impl Shown for PerCamera<u64> {
    fn shown(&self) -> String {
        format!("{self:?}")
    }
}
