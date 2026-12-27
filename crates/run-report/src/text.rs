//! The report as text for people.

use crate::{
    Condition, FileRole, Incident, Omitted, OtherRole, Outcome, RequestState, RunReport,
    SettingsState, Tally, directory::LOG_NAME, history::History, incidents::UNKNOWN_KIND,
};
use cam_recorder_events::SessionEnd;
use cam_recorder_recording::report::safe;
use std::collections::BTreeSet;

pub(crate) fn lines(report: &RunReport) -> Vec<String> {
    let mut lines = vec![format!(
        "Recording session: {}",
        safe(&report.path.display().to_string())
    )];
    let mut line = |indent: usize, text: String| {
        lines.push(format!("{}{}", "  ".repeat(indent), safe(&text)));
    };
    line(1, format!("Outcome: {}", explain(report)));
    for sentence in advice(report) {
        line(1, sentence);
    }
    let history = &report.log.history;
    if let Some(last) = history.last_ns {
        let duration = shown(history.since_start(last));
        let duration = format!("Duration: {duration}, from the first to the last event of the log");
        line(1, duration);
        let cameras = match history.settings.cameras() {
            Some(cameras) => cameras.iter().cloned().collect(),
            None => {
                let stored = report.stored_cameras().into_iter();
                stored.map(str::to_owned).collect()
            }
        };
        line(1, format!("Cameras: {}", list(cameras)));
    }
    for sentence in captures(history) {
        line(1, sentence);
    }
    line(
        1,
        format!(
            "Requests: {} accepted; {} rejected; reasons {}; sources {}",
            history.accepted(),
            history.rejected.total(),
            counted(&history.rejected),
            counted(&history.sources)
        ),
    );
    let states = RequestState::ALL.map(|state| (state, report.count(state)));
    let states = states.iter().filter(|(_, count)| *count > 0);
    let states: Vec<_> = states
        .map(|(state, count)| format!("{}={count}", state.as_str()))
        .collect();
    line(
        1,
        format!("Recordings of accepted requests: {}", list(states)),
    );
    for (request, logged) in report.requests.iter().zip(&history.requests) {
        let reserved = request.event_id.rsplit_once('/');
        let mut name = reserved
            .map_or(&*request.event_id, |(_, name)| name)
            .to_owned();
        let file = request.file.map(|file| &report.recordings[file].name);
        if let Some(file) = file.filter(|file| **file != name) {
            name += &format!(" (on disk: {file})");
        }
        let time = logged
            .acceptance
            .as_ref()
            .map(|request| request.detected_ns);
        if let Some(time) = time.and_then(|time| history.since_start(time)) {
            name = format!("At {time}: {name}");
        }
        let reason = request.reason.as_deref();
        let reason = reason.map_or(String::new(), |reason| format!(" - {reason}"));
        line(2, format!("{name}: {}{reason}", request.state.as_str()));
    }

    line(
        1,
        format!(
            "Files: {} with the name of a recording; {} others; list complete: {}",
            report.recordings.len(),
            report.other_files.len(),
            yes(report.has_all_names)
        ),
    );
    for file in &report.recordings {
        let what = match file.role {
            // It is in the list of the requests.
            FileRole::OfRequest(_) => continue,
            FileRole::SecondName(first) => {
                format!("second name of {}", report.recordings[first].name)
            }
            FileRole::Extra(request) => {
                format!("second file for {}", report.requests[request].event_id)
            }
            FileRole::NotInLog => "not in the log of this run".into(),
            FileRole::Unexplained => "the log does not tell whether it belongs to this run".into(),
        };
        let condition = match &file.condition {
            Condition::Read(facts) => format!(
                "says of itself: completion_state={}, valid={}",
                shown(facts.completion_state.as_ref()),
                shown(facts.valid)
            ),
            other => other.problem().unwrap_or_default(),
        };
        line(2, format!("{}: {what}; {condition}", file.name));
    }
    for file in &report.other_files {
        let what = match &file.role {
            OtherRole::Log => "the log of the run".into(),
            OtherRole::Settings(SettingsState::AsApplied(revision)) => {
                format!("settings of revision {revision}, as in the log")
            }
            OtherRole::Settings(state) => format!("settings, {}", state.as_str()),
            OtherRole::UnfinishedSettings => "settings that were not finished".into(),
            OtherRole::Foreign(what) => format!("{what} that the recorder did not write"),
        };
        line(2, format!("{}: {what}", file.name));
    }

    line(1, "Runtime log:".into());
    let ended = match (&report.log.absence, history.verdict.end) {
        (Some(_), _) => format!("there is no readable {LOG_NAME}"),
        (None, SessionEnd::Unknown(reason)) => format!("unknown, {reason}"),
        (None, SessionEnd::Stopped(_)) => "as the log says".into(),
    };
    line(2, format!("End of the session: {ended}"));
    if let Some(shutdown) = &history.shutdown {
        let triggers = match shutdown.stopped.frame_triggers_stopped {
            Some(stopped) => yes(stopped),
            None => "unknown",
        };
        let output = &shutdown.stopped.acknowledgement_output;
        line(
            2,
            format!(
                "After the stop: acknowledgement output {output}; Frame Triggers stopped: {triggers}"
            ),
        );
    }
    line(
        2,
        format!(
            "Events: {}; damaged lines: {}; unknown events: {}",
            history.event_count(),
            history.unreadable_lines,
            history.unknown_events.total()
        ),
    );
    for (camera, kinds) in history.incidents.by_camera() {
        line(2, format!("Faults of camera {camera}: {}", counted(kinds)));
    }
    for incident in history.incidents.iter() {
        line(2, happened(incident, history));
    }
    for omitted in history.incidents.omitted() {
        line(2, left_out(omitted, history));
    }

    for (label, sentences) in [
        ("Error", &report.problems.errors),
        ("Warning", &report.problems.warnings),
    ] {
        for sentence in &sentences.kept {
            line(1, format!("{label}: {sentence}"));
        }
        if sentences.omitted > 0 {
            line(
                1,
                format!("{label}: {} more are not shown", sentences.omitted),
            );
        }
    }
    lines.push(
        "Metadata inspection only; image payloads/checksums and physical exposure \
         alignment were not verified."
            .into(),
    );
    lines
}

fn happened(incident: &Incident, history: &History) -> String {
    let shown = |time| shown(history.since_start(time));
    let acquisition = incident.acquisition;
    let place = if incident.count == 1 {
        let (line, at) = (incident.line, shown(incident.time));
        format!("At {at} (line {line}, acquisition {acquisition})")
    } else {
        format!(
            "From {} to {} ({} lines from {} to {}, acquisition {acquisition})",
            shown(incident.time),
            shown(incident.last_time),
            incident.count,
            incident.line,
            incident.last_line,
        )
    };
    let kind = incident.kind.as_deref();
    let kind = kind.map_or(String::new(), |kind| format!(" {kind}"));
    format!(
        "{place}: {}{kind}: {}",
        incident.event, incident.description
    )
}

/// The settings of the images, and each change of them.
fn captures(history: &History) -> Vec<String> {
    let mut before = None;
    let changes = history
        .settings
        .revisions()
        .filter_map(|(revision, settings)| {
            let window = (settings.pre_trigger_frames, settings.post_trigger_frames);
            let capture = (settings.frame_rate_hz, window);
            if before.replace(capture) == Some(capture) {
                return None;
            }
            let since = match revision {
                0 => String::new(),
                _ => format!(" since revision {revision} of the settings"),
            };
            let rate = settings.frame_rate_hz.map(|rate| format!("{rate} Hz"));
            Some(format!(
                "Capture{since}: {}; {} frames before and {} after each request",
                shown(rate),
                shown(settings.pre_trigger_frames),
                shown(settings.post_trigger_frames)
            ))
        });
    changes.collect()
}

fn explain(report: &RunReport) -> &'static str {
    let history = &report.log.history;
    let is_open = report.log.absence.is_none()
        && history.other_version.is_none()
        && history.shutdown.is_none();
    match report.outcome() {
        Outcome::Unknown if is_open => {
            "unknown - the recorder is still running or was ended without a clean stop"
        }
        Outcome::Unknown => "unknown - log and files do not show everything that happened",
        Outcome::Inconsistent => {
            "inconsistent - log and files contradict each other, or something is missing or damaged"
        }
        Outcome::Doubtful => {
            "doubtful - a fault in the log can concern recordings that log and files call valid"
        }
        Outcome::Explained => {
            "explained - every request and file is accounted for, but something went wrong or is not \
             known"
        }
        Outcome::Complete if report.requests.is_empty() => {
            "complete - no request was accepted, and nothing went wrong"
        }
        Outcome::Complete => "complete - every accepted request has a valid recording",
    }
}

/// What the states of the recordings mean, and what to do.
fn advice(report: &RunReport) -> Vec<String> {
    let mut sentences = Vec::new();
    let history = &report.log.history;
    if report.count(RequestState::Valid) > 0 && !history.is_whole() {
        sentences.push(
            "Valid recordings: they have no known fault up to the end of the log. A fault that \
             was not logged any more would be missing here"
                .into(),
        );
    }
    let requests = report.requests.iter().zip(&history.requests);
    let doubtful = requests.filter(|(request, _)| request.state == RequestState::Doubtful);
    let segments = doubtful.map(|(_, logged)| logged.recording.segment());
    let doubtful: BTreeSet<_> = segments
        .map(|segment| segment.capture_acquisition_index)
        .collect();
    let mut suspects = history.faults.skipping_cameras(None);
    if doubtful.is_empty() {
        if !suspects.is_empty() {
            let cameras = named(&suspects);
            sentences.push(format!(
                "What to do: check the link of {cameras}, which skipped Frame Triggers"
            ));
        }
        return sentences;
    }
    let mut skipping = BTreeSet::new();
    for acquisition in doubtful {
        skipping.extend(history.faults.skipping_cameras(Some(acquisition)));
        suspects.extend(history.faults.blamed_cameras(acquisition));
    }
    sentences.push(if skipping.is_empty() {
        "Doubtful recordings: images may be missing or not belong together".into()
    } else {
        format!(
            "Doubtful recordings: {} skipped Frame Triggers, so images of different cameras \
             with the same number may not be from the same moment",
            named(&skipping)
        )
    });
    let link = if suspects.is_empty() {
        String::new()
    } else {
        format!(", and the link of {}", named(&suspects))
    };
    sentences.push(format!(
        "What to do: check the doubtful recordings before you use them{link}"
    ));
    sentences
}

fn named(cameras: &BTreeSet<&str>) -> String {
    let word = if cameras.len() == 1 {
        "camera"
    } else {
        "cameras"
    };
    let cameras: Vec<_> = cameras.iter().copied().collect();
    format!("{word} {}", cameras.join(", "))
}

fn left_out(omitted: &Omitted, history: &History) -> String {
    let kind = match omitted.kind.as_deref() {
        None => String::new(),
        Some(UNKNOWN_KIND) => " of an unknown kind".into(),
        Some(kind) => format!(" {kind}"),
    };
    let cameras: BTreeSet<_> = omitted.cameras.iter().map(String::as_str).collect();
    let cameras = if cameras.is_empty() {
        String::new()
    } else {
        format!(" of {}", named(&cameras))
    };
    format!(
        "Not shown: {}{} more {}{kind}{cameras}, the last at {} (line {})",
        if omitted.can_be_fewer { "up to " } else { "" },
        omitted.count,
        omitted.event,
        shown(history.since_start(omitted.last_time)),
        omitted.last_line
    )
}

fn yes(is: bool) -> &'static str {
    if is { "yes" } else { "no" }
}

fn shown(value: Option<impl ToString>) -> String {
    value.map_or("unavailable".into(), |value| value.to_string())
}

fn counted(tally: &Tally) -> String {
    let mut counts: Vec<_> = tally
        .iter()
        .map(|(word, count)| format!("{word}={count}"))
        .collect();
    if tally.others() > 0 {
        counts.push(format!("others={}", tally.others()));
    }
    list(counts)
}

fn list(items: Vec<String>) -> String {
    if items.is_empty() {
        "none recorded".into()
    } else {
        items.join(", ")
    }
}
