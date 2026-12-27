//! Events for a reader that can only take short lines.

use crate::json::{self, Fields};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fmt::Write;

const OMITTED: &str = "details_omitted";
const FAULT: &str = "fault";
const LOSSES: &str = "losses";
const INTEGRITY_FAULTS: &str = "integrity_faults";
const EVENT_ID: &str = "event_id";
const EVENT_ID_SHA256: &str = "event_id_sha256";

/// When and where the event happened, and the result that it reports. These
/// values have a bounded size, so they always fit.
const VERDICT: [&str; 11] = [
    "command_version",
    "code",
    "severity",
    "exit_code",
    "summary",
    "stderr_incomplete",
    "monotonic_ns",
    "acquisition_index",
    "capture_acquisition_index",
    "configuration_revision",
    "valid",
];

/// What was decided about a request, or which part of a capture is meant.
const DECISION: [&str; 7] = [
    "source",
    "decision",
    "rejection_reason",
    "rejection_limit",
    "phase",
    "recording_capacity",
    "outstanding_segments",
];

/// The keys of texts that explain a failure, the best one first.
const CAUSES: [&str; 6] = [
    "failure",
    "failure_cause",
    "error",
    "reason",
    "message",
    "error_description",
];

/// The JSON of a number, a truth value or a fixed word is not longer.
const WORD_BYTES: usize = 40;

/// Leaves out details of an event until its JSON line has at most `limit` bytes.
///
/// The result says `"details_omitted":true`. A key that is missing then means
/// nothing, also where its absence has a meaning in a complete event. What is
/// more important gets its room first:
///
/// 1. the name of the event, its times and indices, and its outcome or summary
/// 2. the identity of the segment, at least its end and its digest
/// 3. what was decided about a request, and the kind of a fault
/// 4. the first words of every cause
/// 5. all other numbers and words
/// 6. the complete identity of the segment
/// 7. some sentences of every cause
/// 8. paths and other texts, then nested values such as a diagnostic
/// 9. the rest of the causes
///
/// The first three always fit if the limit is at least 511, the smallest atomic
/// pipe write, and so does a beginning of the first cause. The `fault` of a
/// recovery is treated like the event itself, because it holds the cause.
///
/// Only a cause is cut. A part of a path or an address is worse than none, and
/// a part of a list looks like a complete one.
///
/// If the `message` is `label: reason`, each of the two is cut for itself, so
/// that a long label does not cost the reason. Without a label it is one text.
pub(super) fn shorten(event: &Fields, label: &str, limit: usize) -> String {
    let mut short = Short::new(event, limit);
    let segment = match event.get(EVENT_ID) {
        Some(Value::String(id)) if !id.is_empty() => Some(&**id),
        _ => None,
    };
    let causes = causes(event, label);
    let mut facts = facts(event, segment.is_some(), &causes);

    for key in VERDICT {
        short.keep_from(event, key);
    }
    if let Some(id) = segment {
        short.identify(id);
    }
    for key in DECISION {
        if event.get(key).is_some_and(is_word) {
            short.keep_from(event, key);
        }
    }
    if let Some(kind) = event.get(FAULT).and_then(|fault| fault.get("kind"))
        && is_word(kind)
    {
        short.keep(Part::Fault, "kind", kind.clone());
    }
    short.explain(&causes, 48);
    let details = facts.split_off(facts.partition_point(|fact| is_word(fact.value)));
    short.add(&facts);
    if let Some(id) = segment {
        short.identify_completely(id);
    }
    short.explain(&causes, 1024);
    short.add(&details);
    short.explain(&causes, limit);
    short.into_line()
}

/// The object of the full event that a value belongs to.
#[derive(Clone, Copy, PartialEq)]
enum Part {
    Event,
    Fault,
}

/// The shortened event while it is put together.
struct Short {
    event: Fields,
    fault: Fields,
    /// The bytes that are left.
    room: usize,
}

impl Short {
    fn new(event: &Fields, limit: usize) -> Self {
        let mut short = Self {
            event: Fields::new(),
            fault: Fields::new(),
            room: limit,
        };
        // Without these the line would mean nothing, whatever the limit is.
        for key in ["event", "event_version"] {
            if let Some(value) = event.get(key) {
                short.event.insert(key.into(), value.clone());
            }
        }
        short.event.insert(OMITTED.into(), true.into());
        if event.get(FAULT).is_some_and(Value::is_object) {
            short.event.insert(FAULT.into(), Fields::new().into());
        }
        short.room = limit.saturating_sub(json::line(&short.event).len());
        short
    }

    fn part(&mut self, part: Part) -> &mut Fields {
        match part {
            Part::Event => &mut self.event,
            Part::Fault => &mut self.fault,
        }
    }

    /// The bytes for a key and its value, with those of an earlier value.
    fn room_for(&mut self, part: Part, key: &str) -> usize {
        let old = self.part(part).get(key);
        let old = old.map_or(0, |old| entry_len(key, old));
        self.room + old
    }

    /// Stores a value, in place of an earlier one, if there is room for it.
    fn keep(&mut self, part: Part, key: &str, value: Value) -> bool {
        let new = entry_len(key, &value);
        let room = self.room_for(part, key);
        let fits = new <= room;
        if fits {
            self.room = room - new;
            self.part(part).insert(key.into(), value);
        }
        fits
    }

    fn keep_from(&mut self, event: &Fields, key: &str) {
        if let Some(value) = event.get(key) {
            self.keep(Part::Event, key, value.clone());
        }
    }

    fn add(&mut self, facts: &[Fact]) {
        for fact in facts {
            if fact.len <= self.room {
                self.keep(fact.part, fact.key, fact.value.clone());
            }
        }
    }

    /// Stores the beginning of every cause, as far as there is room. Each gets
    /// at most `bytes` in JSON.
    fn explain(&mut self, causes: &[Cause], bytes: usize) {
        for cause in causes {
            let empty = entry_len(cause.key, &"".into());
            let room = self.room_for(cause.part, cause.key);
            let room = room.saturating_sub(empty).min(bytes);
            let beginning = cause.beginning(room);
            if !beginning.is_empty() {
                self.keep(cause.part, cause.key, beginning.into());
            }
        }
    }

    /// Stores the identity of a segment in its shortest form.
    fn identify(&mut self, id: &str) {
        let digest = Value::from(sha256(id));
        let abbreviated = entry_len(EVENT_ID, &tail(id, 24).into());
        let abbreviated = abbreviated + entry_len(EVENT_ID_SHA256, &digest);
        if entry_len(EVENT_ID, &id.into()) <= abbreviated {
            self.keep(Part::Event, EVENT_ID, id.into());
        } else {
            // The end of the path has the file name. The digest of the whole
            // identity finds the event in the session log.
            self.keep(Part::Event, EVENT_ID, tail(id, 24).into());
            self.keep(Part::Event, EVENT_ID_SHA256, digest);
        }
    }

    /// Stores as much of the identity of a segment as there is room for.
    fn identify_completely(&mut self, id: &str) {
        let digest = self.event.remove(EVENT_ID_SHA256);
        let freed = digest
            .as_ref()
            .map_or(0, |digest| entry_len(EVENT_ID_SHA256, digest));
        self.room += freed;
        if self.keep(Part::Event, EVENT_ID, id.into()) {
            return;
        }
        if let Some(digest) = digest {
            self.room -= freed;
            self.event.insert(EVENT_ID_SHA256.into(), digest);
        }
        let _ = [192, 96]
            .into_iter()
            .any(|bytes| self.keep(Part::Event, EVENT_ID, tail(id, bytes).into()));
    }

    fn into_line(mut self) -> String {
        if self.fault.is_empty() {
            self.event.remove(FAULT);
        } else {
            self.event.insert(FAULT.into(), self.fault.into());
        }
        json::line(&self.event)
    }
}

/// The bytes of a key and its value in an object, with a comma.
fn entry_len(key: &str, value: &Value) -> usize {
    json::line(&key).len() + json::line(value).len() + 2
}

fn is_word(value: &Value) -> bool {
    !is_nested(value) && json::line(value).len() <= WORD_BYTES
}

fn is_nested(value: &Value) -> bool {
    value.is_object() || value.is_array()
}

/// A value that is stored completely or not at all.
struct Fact<'a> {
    part: Part,
    key: &'a str,
    value: &'a Value,
    /// In the line.
    len: usize,
}

/// The values that are no cause: first the numbers and words, then the texts,
/// then the nested values, and the short ones first.
fn facts<'a>(event: &'a Fields, has_segment: bool, causes: &[Cause]) -> Vec<Fact<'a>> {
    let is_cause = |part, key: &str| {
        causes
            .iter()
            .any(|cause| cause.part == part && cause.key == key)
    };
    let of = |part, fields: &'a Fields| {
        fields
            .iter()
            .filter(move |&(key, _)| !is_cause(part, key))
            .map(move |(key, value)| Fact {
                part,
                key,
                value,
                len: entry_len(key, value),
            })
    };
    let mut facts: Vec<_> = of(Part::Event, event)
        .filter(|fact| match fact.key {
            EVENT_ID => !has_segment,
            FAULT => !fact.value.is_object(),
            // Its first entry is the cause.
            LOSSES => causes.is_empty(),
            _ => true,
        })
        .collect();
    if let Some(Value::Object(fault)) = event.get(FAULT) {
        facts.extend(of(Part::Fault, fault));
    }
    facts.sort_by_cached_key(|fact| (!is_word(fact.value), is_nested(fact.value), fact.len));
    facts
}

/// A text that explains a failure.
struct Cause<'a> {
    part: Part,
    key: &'static str,
    /// What failed, or empty if `text` is everything.
    label: &'a str,
    text: &'a str,
}

/// Between a label and its reason.
const COLON: &str = ": ";

impl Cause<'_> {
    /// The beginning of the label and of the text, together at most so many
    /// bytes in JSON. Each gets half of them, and what the other leaves over.
    fn beginning(&self, bytes: usize) -> String {
        if self.label.is_empty() {
            return beginning(self.text, bytes).into();
        }
        let bytes = bytes.saturating_sub(COLON.len());
        let half = beginning(self.text, bytes / 2);
        let label = beginning(self.label, bytes - text_len(half));
        let text = beginning(self.text, bytes - text_len(label));
        if text.is_empty() {
            return String::new();
        }
        [label, COLON, text].concat()
    }
}

/// The causes in an event, the best one first. That of the fault comes last,
/// because an event with a cause of its own happened after the fault.
fn causes<'a>(event: &'a Fields, label: &'a str) -> Vec<Cause<'a>> {
    let mut causes = causes_of(Part::Event, event);
    if !label.is_empty()
        && let Some(message) = causes.iter_mut().find(|cause| cause.key == "message")
        && let Some(text) = message.text.strip_prefix(label)
        && let Some(reason) = text.strip_prefix(COLON)
        && !reason.is_empty()
    {
        (message.label, message.text) = (label, reason);
    }
    if causes.is_empty()
        && let Some(text) = first_of_list(event)
    {
        causes.push(Cause {
            part: Part::Event,
            key: "failure_cause",
            label: "",
            text,
        });
    }
    if let Some(Value::Object(fault)) = event.get(FAULT) {
        causes.extend(causes_of(Part::Fault, fault));
    }
    causes
}

/// The cause in an event that lists several of them.
fn first_of_list(event: &Fields) -> Option<&str> {
    let first = |key| event.get(key)?.get(0);
    let loss = first(LOSSES).and_then(Value::as_str);
    let fault = || first(INTEGRITY_FAULTS)?.get("reason")?.as_str();
    loss.or_else(fault).filter(|text| !text.is_empty())
}

fn causes_of(part: Part, fields: &Fields) -> Vec<Cause<'_>> {
    CAUSES
        .into_iter()
        .filter_map(|key| {
            let text = fields.get(key)?.as_str()?;
            (!text.is_empty()).then_some(Cause {
                part,
                key,
                label: "",
                text,
            })
        })
        .collect()
}

/// The bytes of a text within a JSON text.
fn text_len(text: &str) -> usize {
    text.chars().map(encoded_len).sum()
}

/// The bytes of a character within a JSON text.
fn encoded_len(c: char) -> usize {
    json::line(&c).len() - 2
}

/// The first characters of a text, at most so many bytes in JSON.
fn beginning(text: &str, bytes: usize) -> &str {
    let mut used = 0;
    let end = text.char_indices().find_map(|(at, c)| {
        used += encoded_len(c);
        (used > bytes).then_some(at)
    });
    &text[..end.unwrap_or(text.len())]
}

/// The last characters of a text, at most 32 and at most so many bytes in JSON.
fn tail(text: &str, bytes: usize) -> &str {
    let mut used = 0;
    let start = text
        .char_indices()
        .rev()
        .take(32)
        .take_while(|&(_, c)| {
            used += encoded_len(c);
            used <= bytes
        })
        .last();
    start.map_or("", |(at, _)| &text[at..])
}

fn sha256(text: &str) -> String {
    let mut digits = String::with_capacity(64);
    for byte in Sha256::digest(text) {
        write!(digits, "{byte:02x}").expect("a string accepts every write");
    }
    digits
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::json;

    const PIPE: usize = 4095;

    fn shortened(fields: &Value, limit: usize) -> Value {
        let line = shorten(&json::fields(fields), "", limit);
        assert!(line.len() <= limit, "{} bytes: {line}", line.len());
        let short: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(short[OMITTED], true);
        assert_eq!(short["event"], fields["event"]);
        short
    }

    #[test]
    fn a_final_event_keeps_its_verdict_before_paths_and_diagnostics() {
        let summary = json!({"accepted": 2, "saved_valid": 1, "saved_invalid": 1,
            "incomplete": 0, "publication_failures": 0, "rejected": 5});
        let finished = json!({"event": "finished", "event_version": 2, "command_version": 1,
            "code": "capture_invalid", "severity": "error", "exit_code": 1, "summary": summary,
            "run_directory": "/data/run", "artifact_paths": vec!["/data/run/clip.h5"; 500]});
        let short = shortened(&finished, PIPE);
        assert_eq!(short["summary"], summary);
        assert_eq!(short["exit_code"], 1);
        assert_eq!(short.get("artifact_paths"), None);

        let error = json!({"event": "error", "event_version": 2, "command_version": 1,
            "code": "recording_failed", "severity": "error", "exit_code": 1,
            "message": "é".repeat(3000), "diagnostic": {"field": "x".repeat(5000)}});
        let short = shortened(&error, PIPE);
        assert_eq!(short["code"], "recording_failed");
        assert_eq!(short.get("diagnostic"), None);
        assert!(short["message"].as_str().unwrap().starts_with("éé"));
    }

    #[test]
    fn a_segment_keeps_its_identity_and_its_first_cause() {
        let event = |id: &str, loss: &str| {
            json!({"event": "frame-loss", "event_version": 2, "monotonic_ns": 7,
                "acquisition_index": 1, "capture_acquisition_index": 1,
                "configuration_revision": 3, "phase": "segment-summary", "valid": false,
                "event_id": id, "losses": [loss, "second"]})
        };
        let id = format!("/data/{}/clip-000004.h5", "é".repeat(200));
        let short = shortened(&event(&id, &"lost ".repeat(2000)), PIPE);
        assert_eq!(short["event_id"], id.as_str());
        assert_eq!(short["valid"], false);
        assert_eq!(short["configuration_revision"], 3);
        let cause = short["failure_cause"].as_str().unwrap();
        assert!(cause.len() >= 256 && "lost ".repeat(2000).starts_with(cause));

        let id = format!("/data/{}/clip-000004.h5", "é".repeat(900));
        let short = shortened(&event(&id, "lost"), PIPE);
        let tail = short["event_id"].as_str().unwrap();
        assert_eq!(tail.chars().count(), 32);
        assert!(tail.ends_with("/clip-000004.h5"));
        assert_eq!(short["event_id_sha256"], sha256(&id));
        assert_eq!(short["failure_cause"], "lost");
    }

    #[test]
    fn the_largest_numbers_leave_room_for_an_identity_in_the_smallest_pipe() {
        // Each of these characters takes 12 bytes.
        let id = "\u{1f3a5}".repeat(32);
        for name in ["integrity-fault", "publication-continuity", "request"] {
            let mut event = json!({"event": name, "event_version": 2,
                "monotonic_ns": u64::MAX, "acquisition_index": u64::MAX,
                "capture_acquisition_index": u64::MAX, "configuration_revision": u64::MAX,
                "event_id": id, "reason": "frames were lost"});
            if name == "request" {
                event["source"] = "front-gpi0".into();
                event["decision"] = "accepted".into();
                event["rejection_reason"] = Value::Null;
                event["recording_capacity"] = u64::MAX.into();
                event["outstanding_segments"] = u64::MAX.into();
            }
            let short = shortened(&event, 511);
            let kept = short["event_id"].as_str().expect(name);
            assert!(!kept.is_empty() && id.ends_with(kept), "{name}: {kept}");
            assert_eq!(short["event_id_sha256"], sha256(&id));
            assert_eq!(short.get("reason").is_some(), name != "request");
        }
    }

    #[test]
    fn the_digest_of_an_identity_is_plain_sha256() {
        assert_eq!(
            sha256("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn startup_loses_its_configuration_but_not_its_numbers() {
        let startup = json!({"event": "startup", "event_version": 2, "monotonic_ns": 5,
            "acquisition_index": 1, "configuration_revision": 0, "camera_count": 2,
            "resolved_configuration": {"cameras": "x".repeat(9000)}});
        let short = shortened(&startup, PIPE);
        assert_eq!(short["camera_count"], 2);
        assert_eq!(short.get("resolved_configuration"), None);
    }

    #[test]
    fn a_long_cause_does_not_cost_the_short_facts() {
        let failure = json!({"event": "cleanup-failure", "event_version": 2, "monotonic_ns": 5,
            "acquisition_index": 1, "configuration_revision": 0, "stage": "runtime-log",
            "error_type": "io", "message": "disk ".repeat(1800)});
        let short = shortened(&failure, PIPE);
        assert_eq!(short["stage"], "runtime-log");
        assert_eq!(short["error_type"], "io");
        let message = short["message"].as_str().unwrap();
        assert!(message.len() > 1000 && failure["message"].as_str().unwrap().starts_with(message));

        let fault = json!({"event": "integrity-fault", "event_version": 2, "monotonic_ns": 5,
            "acquisition_index": 1, "configuration_revision": 0, "kind": "failed-observation",
            "reason": "failed frame observation", "camera_id": "SYN-LEFT", "status": "corrupt",
            "frame_id": null, "error_code": -2024, "error_description": "é".repeat(4096)});
        for limit in [511, PIPE] {
            let mut short = shortened(&fault, limit);
            let description = short["error_description"].as_str().unwrap();
            assert!(!description.is_empty());
            short["error_description"] = fault["error_description"].clone();
            short.as_object_mut().unwrap().remove(OMITTED);
            assert_eq!(short, fault);
        }

        // A part of a path or an address is worse than none.
        let retry = json!({"event": "recovery-retry", "event_version": 2, "monotonic_ns": 5,
            "acquisition_index": 1, "configuration_revision": 0, "episode_attempts": 3,
            "elapsed_ns": 7_000_000_000_u64, "reason": "no cameras", "path": "/data".repeat(900)});
        let short = shortened(&retry, PIPE);
        assert_eq!(short["episode_attempts"], 3);
        assert_eq!(short["elapsed_ns"], 7_000_000_000_u64);
        assert_eq!(short["reason"], "no cameras");
        assert_eq!(short.get("path"), None);
    }

    #[test]
    fn a_diagnostic_does_not_displace_the_outcome() {
        // The diagnostic alone leaves no room for any message.
        for length in 3800..3960 {
            let error = json!({"event": "error", "event_version": 2, "command_version": 1,
                "code": "recording_failed", "severity": "error", "exit_code": 1,
                "message": "Recording failed: disk full", "diagnostic": {"fault": {
                    "kind": "invalid-observation", "reason": "x".repeat(length)}}});
            let short = shortened(&error, PIPE);
            assert_eq!(short["code"], "recording_failed");
            assert_eq!(short["exit_code"], 1);
            assert_eq!(short["message"], "Recording failed: disk full");
        }
    }

    #[test]
    fn the_verdict_and_a_reason_fit_into_the_smallest_pipe() {
        let error = json!({"event": "error", "event_version": 2, "command_version": 1,
            "code": "resources_unavailable", "severity": "error", "exit_code": 1,
            "stderr_incomplete": true, "message": "no room ".repeat(100),
            "summary": {"accepted": u64::MAX, "saved_valid": u64::MAX,
                "saved_invalid": u64::MAX, "incomplete": u64::MAX,
                "publication_failures": u64::MAX, "rejected": u64::MAX}});
        let short = shortened(&error, 511);
        for key in ["code", "exit_code", "stderr_incomplete", "summary"] {
            assert_eq!(short[key], error[key], "{key}");
        }
        assert!(short["message"].as_str().unwrap().starts_with("no room"));

        // Without room for a reason, the whole verdict is still there.
        let mut verdict = short;
        verdict.as_object_mut().unwrap().remove("message");
        let limit = verdict.to_string().len();
        assert_eq!(shortened(&error, limit), verdict);
    }

    #[test]
    fn a_label_and_its_reason_share_the_room() {
        let shortened = |label: &str, reason: &str, limit| {
            let error = json!({"event": "error", "event_version": 2, "command_version": 1,
                "code": "resources_unavailable", "severity": "error", "exit_code": 1,
                "message": format!("{label}: {reason}"), "diagnostic": {"x": "y".repeat(3000)}});
            let line = shorten(&json::fields(&error), label, limit);
            assert!(line.len() <= limit);
            let short: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(short["code"], "resources_unavailable");
            short["message"].as_str().unwrap().to_owned()
        };
        let long = "é/".repeat(900);
        for limit in [511, PIPE] {
            // A short part stays whole and leaves the rest of the room to the other.
            let message = shortened(&long, "disk full: 0 bytes", limit);
            let label = message.strip_suffix(": disk full: 0 bytes").unwrap();
            assert!(
                long.starts_with(label) && label.len() * 4 > limit,
                "{label}"
            );
            let message = shortened("Cannot open a: b", &long, limit);
            let reason = message.strip_prefix("Cannot open a: b: ").unwrap();
            assert!(
                long.starts_with(reason) && reason.len() * 4 > limit,
                "{reason}"
            );
            // Of two long ones each keeps about half.
            let message = shortened(&long, &"x".repeat(9000), limit);
            let (label, reason) = message.split_once(": ").unwrap();
            assert!(
                long.starts_with(label) && label.len() * 8 > limit,
                "{label}"
            );
            assert!(reason.len() * 4 > limit, "{reason}");
        }
    }

    #[test]
    fn a_recovery_keeps_the_fault_that_started_it() {
        let event = json!({"event": "recovery-retry", "event_version": 2, "monotonic_ns": 1350,
            "acquisition_index": 1, "configuration_revision": 1, "episode_attempts": 2,
            "reason": "no cameras", "elapsed_ns": 5,
            "fault": {"kind": "failed-observation", "camera_id": "SYN-LEFT", "frame_id": null,
                "reason": format!("CRC {}", "x".repeat(4092)), "status": "corrupt"}});
        for limit in [511, PIPE] {
            let mut short = shortened(&event, limit);
            let reason = short["fault"]["reason"].as_str().unwrap();
            assert!(reason.starts_with("CRC x"));
            // Nothing else is lost.
            short["fault"]["reason"] = event["fault"]["reason"].clone();
            short.as_object_mut().unwrap().remove(OMITTED);
            assert_eq!(short, event);
        }
    }

    /// Every event of the example session and both final events.
    fn every_kind() -> Vec<Value> {
        let summary = json!({"accepted": 4, "saved_valid": 1, "saved_invalid": 1,
            "incomplete": 1, "publication_failures": 1, "rejected": 2});
        let finals = [
            json!({"event": "finished", "event_version": 2, "command_version": 1,
                "code": "publication_failed", "severity": "error", "exit_code": 1,
                "run_directory": "/data/run", "artifact_paths": ["/data/run/a.h5"],
                "summary": summary}),
            json!({"event": "error", "event_version": 2, "command_version": 1,
                "code": "acquisition_failed", "severity": "error", "exit_code": 1,
                "message": "Acquisition failed: no frame", "summary": summary,
                "diagnostic": {"limit": 5, "fault": {
                    "kind": "invalid-observation", "reason": "no timestamp"}}}),
        ];
        include_str!("../../tests/session.jsonl")
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .chain(finals)
            .collect()
    }

    /// Where the texts are that say why the event happened.
    fn causes_by_name(event: &Value) -> &'static [&'static str] {
        match event["event"].as_str().unwrap() {
            "acknowledgement" => &["/failure"],
            "frame-loss" => &["/losses/0", "/error_description"],
            "writer-complete" | "segment-incomplete" => &["/failure_cause"],
            "request" | "writer-failure" | "integrity-counters" => &["/error"],
            "integrity-fault" => &["/reason", "/error_description"],
            "acquisition-stopped" => &["/integrity_faults/0/reason"],
            "recovery-started" | "recovery-complete" => &["/fault/reason"],
            "recovery-retry" | "recovery-cancelled" => &["/reason", "/fault/reason"],
            "recovery-failed" => &["/message", "/fault/reason"],
            "shutdown-requested" | "publication-drained" | "tuning-roi-suggestion" => &["/reason"],
            "boundary-unavailable"
            | "preview-failure"
            | "notice"
            | "tuning-operation-failed"
            | "failure"
            | "cleanup-failure"
            | "error" => &["/message"],
            _ => &[],
        }
    }

    /// Checks everything that a shortened event promises.
    fn check(event: &Value, limit: usize) {
        let short = shortened(event, limit);
        let shown = || format!("{:.300} -> {short}", event.to_string());
        for key in VERDICT.iter().chain(&["event_version"]) {
            assert_eq!(short.get(key), event.get(key), "{key}: {}", shown());
        }
        for key in DECISION {
            if event.get(key).is_some_and(is_word) {
                assert_eq!(short.get(key), event.get(key), "{key}: {}", shown());
            }
        }
        let id = event["event_id"].as_str().unwrap_or_default();
        if !id.is_empty() && short["event_id"] != id {
            let kept = short["event_id"].as_str().expect("an identity");
            assert!(!kept.is_empty() && id.ends_with(kept), "{}", shown());
            assert_eq!(short["event_id_sha256"], sha256(id));
        }
        let mut rest = short.clone();
        let mut from_list = false;
        for from in causes_by_name(event) {
            let Some(cause) = event.pointer(from).and_then(Value::as_str) else {
                continue;
            };
            from_list = from.contains("/0");
            let to = if from_list { "/failure_cause" } else { from };
            let kept = short.pointer(to).and_then(Value::as_str);
            let kept = kept.unwrap_or_else(|| panic!("no {to}: {}", shown()));
            assert!(!kept.is_empty() && cause.starts_with(kept), "{}", shown());
            *rest.pointer_mut(to).unwrap() = cause.into();
        }
        // What is not a cause is complete or not there at all.
        let rest = rest.as_object_mut().unwrap();
        rest.retain(|key, _| match &**key {
            OMITTED | EVENT_ID | EVENT_ID_SHA256 | FAULT => false,
            "failure_cause" => !from_list,
            _ => true,
        });
        for (key, value) in rest {
            assert_eq!(Some(&*value), event.get(key), "{key}: {}", shown());
        }
        if let Some(fault) = short.get(FAULT) {
            for (key, value) in fault.as_object().unwrap() {
                let full = &event[FAULT][key];
                assert!(value == full || key == "reason", "{key}: {}", shown());
            }
        }
        if event.pointer("/fault/kind").is_some_and(is_word) {
            assert_eq!(short["fault"]["kind"], event["fault"]["kind"]);
        }
    }

    /// Calls `change` for every text that can have any length. An empty text
    /// stands for none, such as the identity in a rejected request.
    fn for_each_text(value: &mut Value, change: &mut impl FnMut(&mut String)) {
        match value {
            Value::String(text) if !text.is_empty() => change(text),
            Value::Array(items) => {
                for item in items {
                    for_each_text(item, change);
                }
            }
            Value::Object(fields) => {
                for (key, value) in fields {
                    if !["event", "code", "severity"].contains(&&**key) {
                        for_each_text(value, change);
                    }
                }
            }
            _ => {}
        }
    }

    const FILLERS: [char; 5] = ['x', 'é', '\u{1f3a5}', '"', '\n'];

    fn inflate(text: &mut String, filler: char, length: usize) {
        text.extend(std::iter::repeat_n(filler, length));
    }

    #[test]
    fn every_event_keeps_identity_and_cause_whatever_text_is_long() {
        for event in every_kind() {
            let mut texts = 0;
            for_each_text(&mut event.clone(), &mut |_| texts += 1);
            for (long, filler) in (0..texts).flat_map(|n| FILLERS.map(|filler| (n, filler))) {
                let mut inflated = event.clone();
                let mut index = 0;
                for_each_text(&mut inflated, &mut |text| {
                    if index == long {
                        inflate(text, filler, 5000);
                    }
                    index += 1;
                });
                for limit in [511, PIPE] {
                    check(&inflated, limit);
                }
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        #[test]
        fn every_event_keeps_identity_and_cause_if_several_texts_are_long(
            mut event in prop::sample::select(every_kind()),
            lengths in prop::collection::vec(
                // A fixed word is either intact or too long for one.
                prop_oneof![2 => Just(0), 1 => WORD_BYTES..200, 2 => 200_usize..5000],
                1..24,
            ),
            filler in prop::sample::select(&FILLERS[..]),
            largest_numbers in any::<bool>(),
            limit in prop_oneof![Just(511_usize), 511_usize..=PIPE],
        ) {
            let mut lengths = lengths.into_iter().cycle();
            for_each_text(&mut event, &mut |text| {
                inflate(text, filler, lengths.next().unwrap());
            });
            if largest_numbers {
                for key in VERDICT.iter().chain(&DECISION) {
                    if let Some(number) = event.get_mut(key).filter(|value| value.is_u64()) {
                        *number = u64::MAX.into();
                    }
                }
            }
            check(&event, limit);
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn every_line_fits_and_names_its_event(
            text in ".{0,800}",
            id in ".{0,800}",
            cause in prop::sample::select(vec!["failure", "error", "reason", "message"]),
            is_final in any::<bool>(),
            limit in prop_oneof![Just(511_usize), 511_usize..4096],
        ) {
            let mut fields = json!({"event": "integrity-fault", "event_version": 2,
                "monotonic_ns": u64::MAX, "acquisition_index": u64::MAX,
                "capture_acquisition_index": u64::MAX, "configuration_revision": u64::MAX,
                "event_id": id, "kind": text, cause: text, "evidence": [text]});
            if is_final {
                fields["command_version"] = 1.into();
                fields["code"] = "acquisition_failed".into();
            }
            let short = shortened(&fields, limit);
            if is_final {
                prop_assert_eq!(&short["code"], "acquisition_failed");
            } else if !id.is_empty() {
                let kept = short["event_id"].as_str().unwrap();
                prop_assert!(id.ends_with(kept) && !kept.is_empty());
            }
        }
    }
}
