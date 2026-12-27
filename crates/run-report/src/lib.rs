//! Compares the log of a whole recorder run with the files in its directory.
//!
//! [`RunReport::new`] gives every accepted request one [`RequestState`] and
//! every entry of the directory one place in the report, so that nothing is
//! counted twice or left out. [`RunReport::outcome`] sums it up.
//!
//! The files prove what is stored, and the log proves what should be. A
//! recording only counts as [valid](RequestState::Valid) if both say so, and a
//! run as [complete](Outcome::Complete) if its log is whole as well.
//!
//! # What it reads
//!
//! Everything but the images, without cameras or their software. The log is
//! read as a stream and can have any length. The memory for a line and for
//! everything that is remembered is limited, and what did not fit is named and
//! makes the outcome [unknown](Outcome::Unknown).
//!
//! Nothing is written, renamed or locked, so a recorder can still be working in
//! the directory. The log is read before the names of the files, so that a
//! recording in the log is always expected among them. If a file changes during
//! the report, the outcome is unknown.
//!
//! # What it cannot find
//!
//! A log or a file that was changed so that both still agree. Checksums of
//! images are not read either.

mod accounting;
mod acknowledgement;
mod clock;
mod conflicts;
mod counters;
mod directory;
mod excerpt;
mod facts;
mod faults;
mod harmless;
mod history;
mod incidents;
mod json;
mod logged_settings;
mod problems;
mod settings;
mod tally;
mod text;
mod timing;

pub use accounting::{FileRole, RequestState};
pub use clock::SinceStart;
pub use excerpt::Excerpt;
pub use facts::{Condition, Facts, StoredCamera};
pub use incidents::{Incident, Incidents, Omitted};
pub use settings::SettingsState;
pub use tally::Tally;

use accounting::{Accounts, Candidate, Knowledge, account};
use cam_recorder_events::{Event, SessionEnd, UnknownEnd};
use cam_recorder_recording::{FileState, open_regular};
use directory::{Entry, EntryKind, LOG_NAME, Listing, Purpose};
use history::History;
use problems::{Problems, plural};
use std::{
    collections::{BTreeSet, HashSet},
    io::{self, BufReader},
    path::{Path, PathBuf},
};

/// How much of a run is kept in memory. What is beyond is named and makes the
/// outcome unknown.
#[derive(Clone, Copy)]
struct Limits {
    /// More than a recorder can need.
    entries: usize,
    /// For all recordings together.
    facts_bytes: usize,
    /// For everything in the log together.
    history_bytes: usize,
}

const LIMITS: Limits = Limits {
    entries: 65_536,
    facts_bytes: 64 * 1024 * 1024,
    history_bytes: 64 * 1024 * 1024,
};

/// When a test can change the directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Moment {
    /// Nothing but the log was read.
    LogRead,
    /// The names are known, too.
    Listed,
    /// Everything was read.
    Read,
}

/// What became of the requests of a run, and what is in its directory.
pub struct RunReport {
    path: PathBuf,
    log: Log,
    requests: Vec<RequestReport>,
    recordings: Vec<RecordingReport>,
    other_files: Vec<OtherFile>,
    has_all_names: bool,
    changed: bool,
    problems: Problems,
}

/// The whole run in one word. The first one that applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Nobody can tell what happened: the log is missing, damaged or ends
    /// early, or something changed while the report was made. The recorder can
    /// still be running.
    Unknown,
    /// The log is whole, but log and files contradict each other, or something is
    /// missing or damaged.
    Inconsistent,
    /// Log and files agree, but a fault in the log can concern recordings that
    /// both call valid. Images can be missing in them, or images of different
    /// cameras in one group were not taken at the same moment.
    Doubtful,
    /// Every request and every file is accounted for, but something went wrong or
    /// is not known: a recording is not valid, the session had a fault, or the
    /// log does not show that it had none.
    Explained,
    /// Every accepted request has a valid recording. Every event of the log was
    /// understood, and all of them are known to be harmless.
    Complete,
}

/// The state of `runtime.jsonl`.
struct Log {
    /// Why it could not be read at all.
    absence: Option<Absence>,
    /// When it was opened.
    state: Option<FileState>,
    history: History,
}

enum Absence {
    Missing,
    Unreadable,
}

/// One accepted Recording Trigger Request.
pub struct RequestReport {
    /// The path that was reserved for the recording.
    pub event_id: String,
    pub state: RequestState,
    /// Why it is not valid, one line that can have control characters.
    pub reason: Option<String>,
    /// The index of its file in [`RunReport::recordings`].
    pub file: Option<usize>,
}

/// A file with the name of a recording.
pub struct RecordingReport {
    pub name: String,
    /// Not if the name is no Unicode. Then `name` cannot open the file.
    pub is_name_exact: bool,
    pub bytes: Option<u64>,
    pub role: FileRole,
    /// The file of this list, by its index, that has this name as well. Also set
    /// if both names belong to requests.
    pub same_as: Option<usize>,
    pub condition: Condition,
}

/// Any other entry of the directory.
pub struct OtherFile {
    pub name: String,
    /// Not if the name is no Unicode. Then `name` cannot open the file.
    pub is_name_exact: bool,
    pub bytes: Option<u64>,
    pub role: OtherRole,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OtherRole {
    Log,
    Settings(SettingsState),
    /// A settings file that was not finished. The recorder does not use it.
    UnfinishedSettings,
    /// No recorder writes it into a run. The text says what it is.
    Foreign(&'static str),
}

impl RunReport {
    /// The serial numbers of the cameras that the recordings name.
    fn stored_cameras(&self) -> BTreeSet<&str> {
        serial_numbers(self.recordings.iter())
    }

    /// Reads the directory of a run, but not the directories in it.
    pub fn new(path: &Path) -> Self {
        Self::with(path, LIMITS, |_| ())
    }

    fn with(path: &Path, limits: Limits, mut reached: impl FnMut(Moment)) -> Self {
        let mut problems = Problems::default();
        let list = || Listing::of(path, limits.entries);
        // A long log takes a while to read.
        let before = list();
        let log = Log::read(&path.join(LOG_NAME), limits, &mut problems);
        reached(Moment::LogRead);
        let listing = list();
        let was_same = before.is_ok_and(|before| listing.as_ref().is_ok_and(|now| *now == before));
        if let Err(error) = &listing {
            problems.error(format!("The directory cannot be read: {error}"));
        }
        let is_listed = listing.is_ok();
        let listing = listing.unwrap_or_default();
        if listing.is_cut {
            problems.error(format!(
                "The directory has more than {} entries, the others were not read",
                limits.entries
            ));
        }
        reached(Moment::Listed);
        let has_all_names = is_listed && !listing.is_cut;
        let (candidates, bytes, other_files) =
            inspect(path, &listing, &log.history, limits, &mut problems);
        reached(Moment::Read);
        let has_vanished = |file: &Candidate| file.condition == Condition::Vanished;
        // A directory that was never listed cannot be compared.
        let changed = is_listed
            && (!was_same
                || !log.is_listed(&listing)
                || candidates.iter().any(has_vanished)
                || !list().is_ok_and(|now| now == listing));
        if changed {
            problems.warning(
                "Files changed while the report was made. The recorder can still be running",
            );
        }
        let known = Knowledge {
            log_is_whole: log.history.is_whole(),
            log_is_open: matches!(
                log.history.end,
                SessionEnd::Unknown(UnknownEnd::NoShutdown | UnknownEnd::Truncated)
            ),
            files_are_complete: has_all_names,
            files_changed: changed,
        };
        let Accounts {
            requests,
            files,
            first_names,
        } = account(
            &log.history,
            &candidates,
            &changed_settings(&other_files),
            known,
            &mut problems,
        );
        check_settings(&log.history, &other_files, has_all_names, &mut problems);

        let requests = requests.into_iter().zip(&log.history.requests);
        let requests = requests.map(|(judged, request)| RequestReport {
            event_id: request.id().to_string(),
            state: judged.state,
            reason: judged.reason,
            file: judged.file,
        });
        let roles = files.into_iter().zip(first_names);
        let recordings = candidates.into_iter().zip(roles).zip(bytes);
        let recordings = recordings.map(|((candidate, (role, same_as)), bytes)| RecordingReport {
            is_name_exact: candidate.name.is_some(),
            name: candidate.shown_name,
            bytes,
            role,
            same_as,
            condition: candidate.condition,
        });
        let mut report = Self {
            path: full(path),
            requests: requests.collect(),
            recordings: recordings.collect(),
            log,
            other_files,
            has_all_names,
            changed,
            problems,
        };
        report.check_readings();
        report.note_what_is_left_out();
        report
    }

    /// Only a reading of the transport counters shows that none of them rose.
    fn check_readings(&mut self) {
        let history = &self.log.history;
        let cameras = history.settings.cameras().filter(|_| history.is_whole());
        if let Some(problem) = cameras.and_then(|cameras| history.named.problem(cameras)) {
            self.problems.warning(problem);
        }
    }

    fn note_what_is_left_out(&mut self) {
        let history = &self.log.history;
        if history.lines_left_out > 0 {
            self.problems.error(format!(
                "The log has more recordings than this report has room for: {} left out. \
                 Only their number is the reason, and `inspect` can read each of the files",
                plural(history.lines_left_out, "line was", "lines were")
            ));
        }
        let unknown = history.unknown_events.total();
        if unknown > 0 {
            let names: Vec<_> = history
                .unknown_events
                .iter()
                .map(|(name, _)| name)
                .collect();
            self.problems.warning(format!(
                "The log has {} that this version does not know: {}",
                plural(unknown, "event", "events"),
                names.join(", ")
            ));
        }
        if history.incidents.has_too_many_cameras() {
            self.problems
                .warning("The log has faults of more cameras than are counted");
        }
    }

    pub fn outcome(&self) -> Outcome {
        let history = &self.log.history;
        let is_inspected = |file: &RecordingReport| file.condition != Condition::NotInspected;
        let is_known = history.is_whole()
            && self.has_all_names
            && !self.changed
            && self.recordings.iter().all(is_inspected);
        let is_valid = |request: &RequestReport| request.state == RequestState::Valid;
        if !is_known {
            Outcome::Unknown
        } else if self.problems.has_contradiction {
            Outcome::Inconsistent
        } else if self.count(RequestState::Doubtful) > 0 {
            Outcome::Doubtful
        } else if self.requests.iter().all(is_valid)
            && !history.incidents.are_serious()
            && !self.problems.has_doubt
        {
            Outcome::Complete
        } else {
            Outcome::Explained
        }
    }

    /// Whether somebody has to look at the run, because something is damaged,
    /// missing or contradictory, or because only this report says that something
    /// is wrong with a recording:
    ///
    /// - A [doubtful](RequestState::Doubtful) recording calls itself valid.
    /// - A [failed](RequestState::Failed) recording that left no file cannot say
    ///   that it is missing.
    ///
    /// A recording that lost an image or was not finished is no error. Its file
    /// or the name of its file says so, and nobody takes it for a good one.
    ///
    /// A log that only ends early is no error either, because the recorder can
    /// still be running. The [outcome](Self::outcome) is unknown then, which a
    /// script has to read as well.
    pub fn has_errors(&self) -> bool {
        !self.problems.errors.kept.is_empty()
    }

    /// One for each accepted request, in the order of the log.
    pub fn requests(&self) -> &[RequestReport] {
        &self.requests
    }

    /// How many requests have a state.
    pub fn count(&self, state: RequestState) -> u64 {
        let same = self
            .requests
            .iter()
            .filter(|request| request.state == state);
        same.count() as u64
    }

    /// The requests that were not accepted, by the reason.
    pub fn rejected(&self) -> &Tally {
        &self.log.history.rejected
    }

    /// The files with the name of a recording, in the order of their names.
    pub fn recordings(&self) -> &[RecordingReport] {
        &self.recordings
    }

    /// Everything else in the directory, in the order of the names.
    pub fn other_files(&self) -> &[OtherFile] {
        &self.other_files
    }

    /// What went wrong during the session.
    pub fn incidents(&self) -> &Incidents {
        &self.log.history.incidents
    }

    /// How the session ended, as far as the log proves it.
    pub fn session_end(&self) -> SessionEnd {
        self.log.history.end
    }

    /// The first 256 sentences about what is damaged, missing or contradictory.
    pub fn errors(&self) -> &[String] {
        &self.problems.errors.kept
    }

    /// The first 256 sentences about what is not known.
    pub fn warnings(&self) -> &[String] {
        &self.problems.warnings.kept
    }

    /// One JSON object. `command` adds the outcome of the command at its end.
    pub fn json(&self, command: &impl serde::Serialize) -> String {
        json::document(self, command)
    }

    /// Lines to read in a terminal. Control characters are escaped.
    pub fn text(&self) -> String {
        text::lines(self).join("\n") + "\n"
    }
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Inconsistent => "inconsistent",
            Self::Doubtful => "doubtful",
            Self::Explained => "explained",
            Self::Complete => "complete",
        }
    }
}

impl Log {
    /// Whether the listing has the log that was read, in the state in which it
    /// was opened, as far as the listing tells.
    fn is_listed(&self, listing: &Listing) -> bool {
        match (&self.absence, listing.log()) {
            (Some(Absence::Unreadable), _) => true,
            // The log can be among the names that were not read.
            (_, None) if listing.is_cut => true,
            (_, listed) => self.state.as_ref() == listed,
        }
    }

    fn read(path: &Path, limits: Limits, problems: &mut Problems) -> Self {
        let max_bytes = limits.history_bytes;
        let nothing = || History::read(io::empty(), max_bytes, &mut Problems::default());
        let absent = |absence| Self {
            absence: Some(absence),
            state: None,
            history: nothing(),
        };
        let opened = EntryKind::of(path).and_then(|kind| match kind {
            EntryKind::File(_) => {
                let file = open_regular(path)?;
                Ok((FileState::of(&file.metadata()?), file))
            }
            EntryKind::NoFile(what) => Err(io::Error::other(format!("it is {what}"))),
            EntryKind::Unknown(problem) => Err(io::Error::other(problem)),
        });
        let (state, file) = match opened {
            Ok(opened) => opened,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                problems.warning(format!(
                    "There is no {LOG_NAME}. This is not the directory of a session, or its log \
                     was removed. Give the directory that has {LOG_NAME}"
                ));
                return absent(Absence::Missing);
            }
            Err(error) => {
                problems.error(format!("{LOG_NAME} cannot be read: {error}"));
                return absent(Absence::Unreadable);
            }
        };
        let history = History::read(BufReader::with_capacity(1 << 16, file), max_bytes, problems);
        if let Some(version) = &history.other_version {
            let version = version.as_deref().unwrap_or("missing");
            problems.error(format!(
                "{LOG_NAME} is not supported: its event_version is {version}, this version reads {}",
                Event::VERSION
            ));
        } else {
            let is_open = history.shutdown.is_none();
            match history.end {
                // The line has a sentence of its own.
                SessionEnd::Unknown(
                    UnknownEnd::NoShutdown | UnknownEnd::Unreadable { .. } | UnknownEnd::Truncated,
                ) => {}
                SessionEnd::Unknown(UnknownEnd::Contradiction { line, .. })
                    if history.contradiction == Some(line) => {}
                SessionEnd::Unknown(reason) => {
                    problems.error(format!("How the session ended is unknown: {reason}"));
                }
                SessionEnd::Stopped(_) => {}
            }
            if is_open {
                problems.warning(
                    "The log has no end. Either the recorder is still running, or it was ended \
                     without a clean stop. Then the acknowledgement output and the Frame \
                     Triggers may still be on",
                );
            }
        }
        Self {
            absence: None,
            state: Some(state),
            history,
        }
    }
}

/// Reads all files but the log.
fn inspect(
    directory: &Path,
    listing: &Listing,
    history: &History,
    limits: Limits,
    problems: &mut Problems,
) -> (Vec<Candidate>, Vec<Option<u64>>, Vec<OtherFile>) {
    let (mut candidates, mut sizes, mut others) = (Vec::new(), Vec::new(), Vec::new());
    let mut held_bytes = 0;
    for Entry { name, kind } in &listing.entries {
        let path = directory.join(name);
        let shown_name = name.to_string_lossy().into_owned();
        let file = match kind {
            EntryKind::File(state) => Ok(state),
            EntryKind::NoFile(what) => Err(format!("it is {what}")),
            EntryKind::Unknown(problem) => Err(problem.clone()),
        };
        let bytes = file.as_ref().ok().map(|state| state.bytes());
        let purpose = match Purpose::of(&shown_name) {
            Purpose::Other if history.saved_settings.contains_key(&shown_name) => Purpose::Settings,
            purpose => purpose,
        };
        let role = match purpose {
            Purpose::Recording => {
                let identity = file.as_ref().ok().and_then(|state| state.identity());
                let condition = match file {
                    Err(obstacle) => Condition::Unreadable(obstacle),
                    Ok(_) if held_bytes > limits.facts_bytes => Condition::NotInspected,
                    Ok(state) => Condition::of(&path, state),
                };
                held_bytes += condition.held_bytes();
                candidates.push(Candidate {
                    name: name.to_str().map(str::to_owned),
                    shown_name,
                    identity,
                    is_obstacle: matches!(kind, EntryKind::NoFile(_)),
                    condition,
                });
                sizes.push(bytes);
                continue;
            }
            Purpose::Log => OtherRole::Log,
            Purpose::Settings => {
                let state = match file {
                    Err(obstacle) => SettingsState::Unreadable(obstacle),
                    Ok(state) => SettingsState::of(&path, state, &shown_name, history),
                };
                state.report(&shown_name, problems);
                OtherRole::Settings(state)
            }
            Purpose::UnfinishedSettings => {
                problems.warning(format!("{shown_name} was not finished"));
                OtherRole::UnfinishedSettings
            }
            Purpose::Other => OtherRole::Foreign(match kind {
                EntryKind::File(_) => "a file",
                EntryKind::NoFile(what) => what,
                EntryKind::Unknown(_) => "unreadable",
            }),
        };
        others.push(OtherFile {
            is_name_exact: name.to_str().is_some(),
            name: shown_name,
            bytes,
            role,
        });
    }
    (candidates, sizes, others)
}

fn serial_numbers<'a>(files: impl Iterator<Item = &'a RecordingReport>) -> BTreeSet<&'a str> {
    let facts = files.filter_map(|file| file.condition.facts());
    let cameras = facts.flat_map(|facts| &facts.cameras);
    let ids = cameras.filter_map(|camera| camera.hardware_id.as_deref());
    ids.collect()
}

/// The revisions whose settings are not the same in their file and in the log.
fn changed_settings(files: &[OtherFile]) -> BTreeSet<u64> {
    let revisions = files.iter().filter_map(|file| match file.role {
        OtherRole::Settings(SettingsState::Changed(revision)) => Some(revision),
        _ => None,
    });
    revisions.collect()
}

/// Settings that the log names must be there.
fn check_settings(
    history: &History,
    files: &[OtherFile],
    has_all_names: bool,
    problems: &mut Problems,
) {
    if !has_all_names {
        return;
    }
    let is_settings = |file: &&OtherFile| matches!(file.role, OtherRole::Settings(_));
    let files = files.iter().filter(is_settings);
    let names: HashSet<&str> = files.map(|file| file.name.as_str()).collect();
    for (name, revision) in &history.saved_settings {
        if !names.contains(name.as_str()) {
            problems.error(format!(
                "{name} with the settings of revision {revision} is missing"
            ));
        }
    }
}

/// Links are followed so that the report names the directory that was read. The
/// Windows form of such a path starts with `\\?\`, which few programs accept.
fn full(path: &Path) -> PathBuf {
    let full = if cfg!(windows) {
        std::path::absolute(path)
    } else {
        path.canonicalize().or_else(|_| std::path::absolute(path))
    };
    full.unwrap_or_else(|_| path.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::fs;

    /// A whole session without a request.
    const SESSION: &str = concat!(
        r#"{"event":"session-start","event_version":2,"monotonic_ns":5,"#,
        r#""acquisition_index":1,"configuration_revision":0,"#,
        r#""configuration_path":"/etc/syn.toml","run_directory":"/data/syn"}"#,
        "\n",
        r#"{"event":"shutdown-complete","event_version":2,"monotonic_ns":9,"#,
        r#""acquisition_index":1,"configuration_revision":0,"summary":{"accepted":0,"#,
        r#""saved_valid":0,"saved_invalid":0,"incomplete":0,"publication_failures":0,"#,
        r#""rejected":0},"acknowledgement_output":"not-opened","#,
        r#""frame_triggers_stopped":null,"outstanding_segments":0}"#,
        "\n"
    );

    fn accepted(number: u64) -> String {
        format!(
            concat!(
                r#"{{"event":"request","event_version":2,"monotonic_ns":7,"#,
                r#""acquisition_index":1,"configuration_revision":0,"source":"keyboard","#,
                r#""detected_ns":1,"configured_input":"Ctrl+R","decision_timestamp_ns":2,"#,
                r#""event_id":"/data/syn/{}.h5","capture_acquisition_index":1,"#,
                r#""decision":"accepted","recording_capacity":2,"outstanding_segments":1,"#,
                r#""rejection_reason":null,"boundary_committed_ns":3}}"#
            ),
            number
        )
    }

    fn line(name: &str, revision: u64, facts: Value) -> String {
        let mut line = json!({"event": name, "event_version": 2, "monotonic_ns": 7,
            "acquisition_index": 1, "configuration_revision": revision});
        let Value::Object(facts) = facts else {
            panic!("no facts");
        };
        line.as_object_mut().unwrap().extend(facts);
        line.to_string()
    }

    fn settings() -> Value {
        json!({"camera1": {"hardware_id": "SYN-A"},
            "recording": {"pre_trigger_frames": 2, "post_trigger_frames": 3,
                "keyboard_binding": "Ctrl+R"}})
    }

    /// Puts lines into the session, during which the cameras are open.
    fn session_with(lines: Vec<String>, revision: u64, failures: u64) -> String {
        let (start, _) = SESSION.split_once('\n').unwrap();
        let mut log = vec![start.to_owned()];
        log.push(line(
            "startup",
            0,
            json!({"configuration_path": "/etc/syn.toml", "run_directory": "/data/syn",
                "run_id": "0a", "filename_template": "clip", "configuration_sha256": "1",
                "effective_configuration_path": "/data/syn/effective-session.toml",
                "camera_count": 1, "recording_capacity": 2, "outstanding_segments": 0,
                "frame_rate_hz": 100.0, "pre_trigger_frames": 2, "post_trigger_frames": 3,
                "keyboard_binding": "Ctrl+R", "front_gpio_enabled": false,
                "resolved_configuration": settings(), "requested_configuration": {},
                "requested_configuration_sha256": "2",
                "machine": {"node": "syn-host", "platform": "syn", "cpu_count": 8}}),
        ));
        log.extend(lines);
        log.push(line(
            "acquisition-stopped",
            revision,
            json!({"frame_triggers_stopped": true, "preallocated_image_bytes": 0,
                "camera_timing": {}, "capture_timeout_ms": 1000, "frame_ids": {},
                "frame_id_sources": {}, "trigger_eligible": false, "observed_counts": {},
                "observation_losses": 0, "outstanding_segments": 0, "transport_counters": null,
                "transport_counter_error": null, "integrity_faults": [],
                "preview_failure_message": null, "ready_frame_counts": null,
                "ready_frame_count_error": null, "processes": [], "resident_bytes": 0}),
        ));
        log.push(line(
            "shutdown-complete",
            revision,
            json!({"summary": {"accepted": failures, "saved_valid": 0, "saved_invalid": 0,
                    "incomplete": 0, "publication_failures": failures, "rejected": 0},
                "acknowledgement_output": "low", "frame_triggers_stopped": true,
                "outstanding_segments": 0}),
        ));
        log.join("\n") + "\n"
    }

    /// A whole session with a recording that could not be written.
    fn failed_session() -> String {
        let about = |name: &str, mut facts: Value| {
            facts["event_id"] = json!("/data/syn/1.h5");
            facts["capture_acquisition_index"] = json!(1);
            line(name, 0, facts)
        };
        let acknowledged = |phase: &str| {
            let facts = json!({"phase": phase, "failure": null, "repeated_failure": false,
                "high_started_ns": 1, "high_completed_ns": 2, "low_started_ns": 3,
                "low_completed_ns": 4});
            about("acknowledgement", facts)
        };
        let lines = vec![
            line(
                "lifecycle",
                0,
                json!({"state": "armed", "request_gate": "open"}),
            ),
            accepted(1),
            acknowledged("command-issued"),
            about("capture-complete", json!({"frame_counts": {"SYN-A": 5}})),
            acknowledged("completed"),
            about(
                "frame-loss",
                json!({"phase": "segment-summary", "valid": true, "losses": [],
                    "repeated_failure": false}),
            ),
            about(
                "writer-start",
                json!({"path": "/data/syn/1.h5", "outstanding_segments": 1}),
            ),
            about("writer-failure", json!({"error": "disk full"})),
        ];
        session_with(lines, 0, 1)
    }

    fn run() -> tempfile::TempDir {
        let run = tempfile::tempdir().unwrap();
        fs::write(run.path().join(LOG_NAME), SESSION).unwrap();
        fs::write(run.path().join("notes"), "short").unwrap();
        run
    }

    fn changed_at(moment: Moment, run: &Path, change: impl Fn(&Path)) -> RunReport {
        RunReport::with(run, LIMITS, |reached| {
            if reached == moment {
                change(run);
            }
        })
    }

    /// The recorder can write while the report is made.
    #[test]
    fn a_change_during_the_report_makes_the_outcome_unknown() {
        let changes: [fn(&Path); 7] = [
            |run| fs::write(run.join("clip.incomplete.h5"), "").unwrap(),
            |run| fs::write(run.join("notes"), "longer than before").unwrap(),
            |run| fs::remove_file(run.join("notes")).unwrap(),
            |run| fs::rename(run.join("notes"), run.join("other")).unwrap(),
            |run| fs::write(run.join(LOG_NAME), SESSION.repeat(2)).unwrap(),
            |run| fs::remove_file(run.join(LOG_NAME)).unwrap(),
            |run| {
                // Windows can give a file of the same size the same time as well.
                let length = if cfg!(unix) { 1 } else { 2 };
                fs::write(run.join("new"), SESSION.repeat(length)).unwrap();
                fs::rename(run.join("new"), run.join(LOG_NAME)).unwrap();
            },
        ];
        for (index, change) in changes.into_iter().enumerate() {
            let run = run();
            let report = RunReport::new(run.path());
            assert_eq!(report.outcome(), Outcome::Complete, "{:?}", report.errors());
            let report = changed_at(Moment::Read, run.path(), change);
            assert_eq!(report.outcome(), Outcome::Unknown, "{index}");
            assert!(report.warnings()[0].starts_with("Files changed"), "{index}");
        }
    }

    /// Whoever sets the old time of a file still leaves the time of doing so.
    #[cfg(unix)]
    #[test]
    fn a_change_with_the_old_time_and_size_is_noticed() {
        let run = run();
        let report = changed_at(Moment::Read, run.path(), |run| {
            let path = run.join("notes");
            let modified = fs::metadata(&path).unwrap().modified().unwrap();
            fs::write(&path, "SHORT").unwrap();
            let file = fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(modified).unwrap();
        });
        assert_eq!(report.outcome(), Outcome::Unknown);
    }

    /// The events of the old log say nothing about the files of the new one.
    #[test]
    fn a_log_that_changes_before_the_files_are_listed_is_noticed() {
        let changes: [fn(&Path); 2] = [
            |log| fs::write(log, SESSION.repeat(2)).unwrap(),
            |log| fs::remove_file(log).unwrap(),
        ];
        for change in changes {
            let run = run();
            let report = changed_at(Moment::LogRead, run.path(), |run| {
                change(&run.join(LOG_NAME));
            });
            assert_eq!(report.outcome(), Outcome::Unknown);
            assert!(report.warnings()[0].starts_with("Files changed"));
        }
    }

    /// The recorder removes the second name after it has published a file.
    #[test]
    fn a_name_that_was_just_removed_is_no_second_file() {
        let run = tempfile::tempdir().unwrap();
        fs::write(run.path().join(LOG_NAME), accepted(1) + "\n").unwrap();
        for name in ["1.h5", "1.incomplete.h5"] {
            fs::write(run.path().join(name), "no recording").unwrap();
        }
        let report = changed_at(Moment::Listed, run.path(), |run| {
            fs::remove_file(run.join("1.incomplete.h5")).unwrap();
        });
        assert_eq!(report.requests()[0].state, RequestState::Damaged);
        assert_eq!(report.recordings()[0].role, FileRole::OfRequest(0));
        assert_eq!(report.recordings()[1].role, FileRole::Unexplained);
    }

    #[cfg(unix)]
    #[test]
    fn only_the_file_that_was_listed_is_read() {
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret.h5");
        fs::write(&secret, "outside of the run").unwrap();
        let sound = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../recording/tests/data/valid.h5"
        );
        let exchanges: [&dyn Fn(&Path); 5] = [
            &|clip| assert!(fs::copy(sound, clip).unwrap() > 0),
            &|clip| std::os::unix::fs::symlink(&secret, clip).unwrap(),
            &|clip| fs::write(clip, "another file").unwrap(),
            &|clip| fs::create_dir(clip).unwrap(),
            &|clip| {
                use std::os::unix::fs::PermissionsExt;
                fs::write(clip, "another file").unwrap();
                fs::set_permissions(clip, fs::Permissions::from_mode(0o000)).unwrap();
            },
        ];
        for exchange in exchanges {
            let run = run();
            let clip = run.path().join("clip.h5");
            fs::write(&clip, "no recording").unwrap();
            let report = changed_at(Moment::Listed, run.path(), |run| {
                // The old file keeps its number, so that no other one gets it.
                fs::rename(&clip, run.join("old")).unwrap();
                exchange(&clip);
            });
            assert_eq!(report.recordings()[0].condition, Condition::Vanished);
            assert_eq!(report.outcome(), Outcome::Unknown);
        }
    }

    /// Such a file can be sound, only its writer was not ready.
    #[test]
    fn a_file_that_changes_before_it_is_read_is_not_called_damaged() {
        let run = run();
        let clip = run.path().join("clip.h5");
        fs::write(&clip, "no recording").unwrap();
        let report = changed_at(Moment::Listed, run.path(), |_| {
            fs::write(&clip, "still no recording").unwrap();
        });
        let condition = &report.recordings()[0].condition;
        assert!(
            matches!(condition, Condition::Unreadable(_)),
            "{condition:?}"
        );
        assert_eq!(report.outcome(), Outcome::Unknown);
    }

    #[test]
    fn what_is_beyond_a_limit_is_named_and_makes_the_outcome_unknown() {
        let run = run();
        for name in ["a.h5", "b.h5"] {
            fs::write(run.path().join(name), "no recording").unwrap();
        }
        let with = |limits| RunReport::with(run.path(), limits, |_| ());
        let report = with(Limits {
            entries: 3,
            ..LIMITS
        });
        assert_eq!(report.outcome(), Outcome::Unknown);
        assert!(report.errors()[0].contains("more than 3 entries"));
        let document: Value = serde_json::from_str(&report.json(&())).unwrap();
        assert_eq!(document["summary"]["stored_frame_count_complete"], false);
        let report = with(Limits {
            facts_bytes: 0,
            ..LIMITS
        });
        assert_eq!(report.outcome(), Outcome::Unknown);
        assert_eq!(report.recordings()[1].condition, Condition::NotInspected);
        assert_ne!(report.recordings()[0].condition, Condition::NotInspected);
        assert_eq!(with(LIMITS).outcome(), Outcome::Inconsistent);
    }

    #[test]
    fn requests_beyond_the_limit_are_counted_as_left_out() {
        let run = tempfile::tempdir().unwrap();
        let end = SESSION.lines().last().unwrap();
        let end = end.replace(r#""accepted":0"#, r#""accepted":3"#);
        let log = [accepted(1), accepted(2), accepted(3), end].join("\n") + "\n";
        fs::write(run.path().join(LOG_NAME), log).unwrap();
        let limits = Limits {
            history_bytes: 0,
            ..LIMITS
        };
        let report = RunReport::with(run.path(), limits, |_| ());
        assert_eq!(report.requests().len(), 1);
        assert_eq!(report.outcome(), Outcome::Unknown);
        let sentence = "2 lines were left out";
        assert!(report.errors().iter().any(|error| error.contains(sentence)));
    }

    /// A log can name ever more files for the same settings.
    #[test]
    fn names_of_settings_files_beyond_the_limit_are_left_out() {
        let applied = |name: u64| {
            format!(
                concat!(
                    r#"{{"event":"configuration-applied","event_version":2,"monotonic_ns":7,"#,
                    r#""acquisition_index":1,"configuration_revision":1,"#,
                    r#""configuration_sha256":"1","resolved_configuration":{{}},"#,
                    r#""requested_configuration":{{}},"snapshot":"/data/syn/{}.toml"}}"#
                ),
                name
            )
        };
        let start = SESSION.lines().next().unwrap().to_owned();
        let names = (0..100).map(applied);
        let log: Vec<_> = std::iter::once(start).chain(names).collect();
        let run = tempfile::tempdir().unwrap();
        fs::write(run.path().join(LOG_NAME), log.join("\n") + "\n").unwrap();
        let names = |history_bytes| {
            let limits = Limits {
                history_bytes,
                ..LIMITS
            };
            let report = RunReport::with(run.path(), limits, |_| ());
            let history = &report.log.history;
            (history.saved_settings.len() as u64, history.lines_left_out)
        };
        let all = names(LIMITS.history_bytes);
        assert_eq!(all.1, 0);
        let (kept, left_out) = names(2_000);
        assert!((1..all.0).contains(&kept), "{kept}");
        assert_eq!(kept + left_out, all.0);
    }

    fn are_states_final(report: &RunReport) -> bool {
        let json: Value = serde_json::from_str(&report.json(&())).unwrap();
        json["summary"]["request_states_final"].as_bool().unwrap()
    }

    /// The log is whole, but the file of the failed recording is not known.
    #[test]
    fn the_states_are_only_final_if_the_outcome_is_known() {
        let run = run();
        fs::write(run.path().join(LOG_NAME), failed_session()).unwrap();
        fs::write(run.path().join("1.incomplete.h5"), "no recording").unwrap();
        let report = RunReport::new(run.path());
        assert_ne!(report.outcome(), Outcome::Unknown, "{}", report.text());
        assert!(are_states_final(&report));

        let limits = Limits {
            entries: 1,
            ..LIMITS
        };
        let report = RunReport::with(run.path(), limits, |_| ());
        assert_eq!(report.outcome(), Outcome::Unknown);
        assert!(!are_states_final(&report));
        let says_changed = |one: &String| one.starts_with("Files changed");
        assert!(!report.warnings().iter().any(says_changed));

        let report = changed_at(Moment::Listed, run.path(), |run| {
            fs::rename(run.join("1.incomplete.h5"), run.join("saved.h5")).unwrap();
        });
        assert_eq!(report.outcome(), Outcome::Unknown);
        assert!(!are_states_final(&report));
        let sentence = "1.h5: failed - disk full; files changed while the report was made, so \
                        something of it can be left";
        let has = |all: &[String]| all.iter().any(|one| one == sentence);
        assert!(has(report.warnings()), "{:?}", report.warnings());
        assert!(!report.errors().iter().any(|one| one.starts_with("1.h5")));
    }

    /// Its file can be among those that were not listed.
    #[test]
    fn a_failed_recording_is_only_an_error_if_all_files_are_known() {
        let run = run();
        fs::write(run.path().join(LOG_NAME), failed_session()).unwrap();
        for (entries, sentence, is_error) in [
            (2, "1.h5: failed - disk full; nothing of it is left", true),
            (
                1,
                "1.h5: failed - disk full; not all files of the directory are known",
                false,
            ),
        ] {
            let limits = Limits { entries, ..LIMITS };
            let report = RunReport::with(run.path(), limits, |_| ());
            assert_eq!(report.requests()[0].state, RequestState::Failed);
            let has = |all: &[String]| all.iter().any(|one| one == sentence);
            assert_eq!(has(report.errors()), is_error, "{:?}", report.errors());
            assert_eq!(has(report.warnings()), !is_error);
        }
    }

    /// The log is read first, and a long one takes a while.
    #[test]
    fn a_file_that_vanishes_while_the_log_is_read_is_noticed() {
        let run = run();
        fs::write(run.path().join(LOG_NAME), failed_session()).unwrap();
        fs::write(run.path().join("1.incomplete.h5"), "no recording").unwrap();
        let report = changed_at(Moment::LogRead, run.path(), |run| {
            fs::remove_file(run.join("1.incomplete.h5")).unwrap();
        });
        assert_eq!(report.outcome(), Outcome::Unknown);
        assert!(!are_states_final(&report));
        let says_changed = |one: &String| one.starts_with("Files changed");
        assert!(report.warnings().iter().any(says_changed));
        let is_about_it = |one: &String| one.starts_with("1.h5: failed");
        assert!(report.warnings().iter().any(is_about_it));
        assert!(!report.errors().iter().any(is_about_it));
    }

    /// A later line can tell more about settings that are known.
    #[test]
    fn known_settings_do_not_grow_beyond_the_limit() {
        let long = "2".repeat(10_000);
        let applied = |revision: u64| {
            let facts = json!({"configuration_sha256": "1", "resolved_configuration": settings(),
                "requested_configuration": {}, "snapshot": "/data/syn/1.toml"});
            line("configuration-applied", revision, facts)
        };
        let started = |revision: u64| {
            let startup = session_with(Vec::new(), 0, 0);
            let mut startup: Value = serde_json::from_str(startup.lines().nth(1).unwrap()).unwrap();
            startup["configuration_revision"] = json!(revision);
            startup["requested_configuration_sha256"] = json!(long);
            startup.to_string()
        };
        let lines = (1..=20).map(applied).chain((1..=20).map(started));
        let run = tempfile::tempdir().unwrap();
        let log = session_with(lines.collect(), 20, 0);
        fs::write(run.path().join(LOG_NAME), log).unwrap();
        for (history_bytes, is_enough) in [(10_000, false), (1 << 20, true)] {
            let limits = Limits {
                history_bytes,
                ..LIMITS
            };
            let report = RunReport::with(run.path(), limits, |_| ());
            let history = &report.log.history;
            let held = history.settings.held_bytes();
            assert_eq!(held > 200_000, is_enough, "{held}");
            assert!(is_enough || held < 10_000 + 2 * long.len(), "{held}");
            assert_eq!(history.lines_left_out == 0, is_enough);
        }
    }

    /// Only the first of these lines has anything to remember.
    #[test]
    fn a_repeated_line_takes_no_room_from_other_requests() {
        let log = failed_session();
        let is_about = |line: &&str| line.contains("1.h5");
        let about: Vec<_> = log.lines().filter(is_about).collect();
        let repeated = about.iter().map(|line| format!("{line}\n").repeat(500));
        let log = log.clone() + &repeated.collect::<String>() + &accepted(2) + "\n";
        let run = tempfile::tempdir().unwrap();
        fs::write(run.path().join(LOG_NAME), log).unwrap();
        let limits = Limits {
            history_bytes: 20_000,
            ..LIMITS
        };
        let report = RunReport::with(run.path(), limits, |_| ());
        assert_eq!(report.requests().len(), 2);
        assert_eq!(report.log.history.lines_left_out, 0);
    }

    #[test]
    fn long_texts_of_recordings_count_for_the_limit() {
        let left_out = |cause: &str| {
            let log = failed_session().replace("disk full", cause);
            let logs = (3..23).map(|number| log.replace("1.h5", &format!("{number}.h5")));
            let lines = logs.flat_map(|log| {
                let lines = log.lines().map(str::to_owned);
                lines
                    .filter(|line| line.contains(".h5"))
                    .collect::<Vec<_>>()
            });
            let log = session_with(lines.collect(), 0, 20);
            let limit = 20 * 2 * size_of::<history::LoggedRequest>() + 10_000;
            let history = History::read(log.as_bytes(), limit, &mut Problems::default());
            history.lines_left_out
        };
        assert_eq!(left_out("full"), 0);
        assert!(left_out(&"full".repeat(2_000)) > 0);
    }

    /// The log itself is whole here, so only what was left out is not known.
    #[test]
    fn settings_beyond_the_limit_make_the_outcome_unknown() {
        let applied = |revision: u64| {
            let facts = json!({"configuration_sha256": "1", "resolved_configuration": settings(),
                "requested_configuration": {},
                "snapshot": format!("/data/syn/{revision}.toml")});
            line("configuration-applied", revision, facts)
        };
        let log = session_with(vec![applied(1), applied(2)], 2, 0);
        let run = tempfile::tempdir().unwrap();
        fs::write(run.path().join(LOG_NAME), log).unwrap();
        // The files with the settings are missing.
        assert_eq!(RunReport::new(run.path()).outcome(), Outcome::Inconsistent);
        let limits = Limits {
            history_bytes: 0,
            ..LIMITS
        };
        let report = RunReport::with(run.path(), limits, |_| ());
        assert_eq!(report.outcome(), Outcome::Unknown);
    }
}
