//! What this crate says about a session.

use super::text;
use cam_recorder_events::{
    Decision, Event, EventBody, EventRenderer, LogReader, Outcome, RecordStatus, SessionEnd,
    StatusStream, Style,
};
use serde_json::Value;

/// The verdict on the log. `CaptureInvalid` is a success too.
pub fn judge_log(events: &[Value]) -> Option<Outcome> {
    let log = text(events);
    let mut reader = LogReader::new(log.as_bytes());
    reader.by_ref().for_each(drop);
    match reader.session_end() {
        SessionEnd::Stopped(summary) if reader.reported_trouble().is_none() => {
            success(Outcome::of_session(&summary))
        }
        _ => None,
    }
}

fn success(outcome: Outcome) -> Option<Outcome> {
    matches!(outcome, Outcome::Ok | Outcome::CaptureInvalid).then_some(outcome)
}

/// The same verdict while the session runs, which needs no text.
pub fn judge(events: &[Event]) -> Option<Outcome> {
    let (mut run, mut accepted, mut stored) = (None, Vec::new(), Vec::new());
    let [output, errors] = [(); 2].map(|()| StatusStream::disabled());
    let renderer = EventRenderer::new(Style::PLAIN, false);
    let mut status = RecordStatus::text(output, errors, renderer, Style::PLAIN);
    for event in events {
        status.event(event);
        match &event.body {
            EventBody::SessionStart(start) => run = Some(start.run_directory.clone()),
            EventBody::Request(request) => {
                if let Decision::Accepted { segment, .. } = &request.decision {
                    accepted.push(segment.event_id.to_string());
                }
            }
            EventBody::WriterComplete(complete) => stored.push(complete.path.clone()),
            _ => {}
        }
    }
    accepted.retain(|path| stored.contains(path));
    let outcome = status.finished(run.as_deref(), &accepted);
    success(outcome)
}

/// Nothing if this version knows no such event or cannot read its facts.
pub fn read(event: &Value) -> Option<Event> {
    let line = format!("{event}\n");
    let record = LogReader::new(line.as_bytes()).next()?.content.ok()?;
    record.into_event()
}
