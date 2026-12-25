//! Events for a reader that can only take short lines.

use crate::json::{self, Fields};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{fmt::Write, iter};

const OMITTED: &str = "details_omitted";

/// Leaves out details of a JSON line until it has at most `limit` bytes.
///
/// The result says `"details_omitted":true`. A final event keeps its outcome
/// and summary, and an event of a segment the end of its identity. This fits if
/// the limit is at least 511, the smallest atomic pipe write. The beginning of
/// the first cause follows as far as there is room.
pub(super) fn shorten(line: &str, limit: usize) -> String {
    let fields: Fields = serde_json::from_str(line).expect("the line is an encoded event");
    let has_segment = matches!(fields.get("event_id"), Some(Value::String(id)) if !id.is_empty());
    if fields.contains_key("command_version") {
        shorten_final(fields, limit)
    } else if has_segment {
        shorten_segment(&fields, limit)
    } else {
        shorten_other(fields, limit)
    }
}

fn encode(fields: &Fields, limit: usize) -> Option<String> {
    let line = json::line(fields);
    (line.len() <= limit).then_some(line)
}

fn select(fields: &Fields, keys: &[&str]) -> Fields {
    let mut selected: Fields = keys
        .iter()
        .filter_map(|&key| Some((key.to_owned(), fields.get(key)?.clone())))
        .collect();
    selected.insert(OMITTED.into(), true.into());
    selected
}

/// The line with nothing left but the kind of event.
fn name_only(fields: &Fields) -> String {
    json::line(&select(fields, &["event", "event_version"]))
}

/// Adds the longest beginning of a text that fits, halving it until it does.
fn encode_with_text(mut fields: Fields, key: &str, text: &str, limit: usize) -> Option<String> {
    let mut length = text.chars().count().min(limit);
    loop {
        let part: String = text.chars().take(length).collect();
        fields.insert(key.into(), part.into());
        if let Some(line) = encode(&fields, limit) {
            return Some(line);
        }
        if length == 0 {
            return None;
        }
        length /= 2;
    }
}

fn shorten_final(fields: Fields, limit: usize) -> String {
    let mut verdict = select(
        &fields,
        &[
            "event",
            "event_version",
            "command_version",
            "code",
            "severity",
            "exit_code",
            "summary",
            "diagnostic",
        ],
    );
    if encode(&verdict, limit).is_none() {
        verdict.remove("diagnostic");
    }
    match fields.get("message").and_then(Value::as_str) {
        Some(message) => encode_with_text(verdict, "message", message, limit),
        None => encode(&verdict, limit),
    }
    .unwrap_or_else(|| name_only(&fields))
}

fn shorten_segment(fields: &Fields, limit: usize) -> String {
    let mut keys = vec![
        "event",
        "event_version",
        "monotonic_ns",
        "configuration_revision",
        "acquisition_index",
        "capture_acquisition_index",
        "valid",
    ];
    let is_result = matches!(
        fields.get("event").and_then(Value::as_str),
        Some("writer-complete" | "writer-failure" | "segment-incomplete")
    );
    if !is_result {
        keys.extend([
            "phase",
            "source",
            "decision",
            "rejection_reason",
            "recording_capacity",
            "outstanding_segments",
        ]);
    }
    let selected = select(fields, &keys);
    let id = fields["event_id"].as_str().unwrap_or_default();
    let (cause_key, cause) = first_cause(fields).unwrap_or(("failure_cause", ""));

    let mut complete = selected.clone();
    complete.insert("event_id".into(), id.into());
    // The end of the path has the file name. The digest of the whole identity
    // finds the event in the session log.
    let mut abbreviated = selected;
    abbreviated.insert("event_id_sha256".into(), sha256(id).into());
    let identified: Vec<Fields> = iter::once(complete)
        .chain([192, 96, 24].map(|bytes| {
            let mut fields = abbreviated.clone();
            fields.insert("event_id".into(), tail(id, bytes).into());
            fields
        }))
        .collect();

    // A few characters of the cause are worth more than the whole path, but the
    // identity is worth more than the cause.
    if !cause.is_empty() {
        for with_id in &identified {
            for length in [256, 128, 64, 32, 16, 8, 4] {
                let mut with_cause = with_id.clone();
                let part: String = cause.chars().take(length).collect();
                with_cause.insert(cause_key.into(), part.into());
                if let Some(line) = encode(&with_cause, limit) {
                    return line;
                }
            }
        }
    }
    identified
        .iter()
        .find_map(|with_id| encode(with_id, limit))
        .unwrap_or_else(|| name_only(fields))
}

/// The last characters of a text, at most 32 and at most so many bytes in JSON.
fn tail(text: &str, bytes: usize) -> &str {
    let mut room = bytes;
    let start = text
        .char_indices()
        .rev()
        .take(32)
        .take_while(|&(at, c)| {
            let encoded = json::line(&&text[at..at + c.len_utf8()]).len() - 2;
            let fits = encoded <= room;
            room = room.saturating_sub(encoded);
            fits
        })
        .last();
    start.map_or("", |(at, _)| &text[at..])
}

fn shorten_other(mut fields: Fields, limit: usize) -> String {
    let minimal = select(
        &fields,
        &[
            "event",
            "event_version",
            "monotonic_ns",
            "acquisition_index",
            "configuration_revision",
            "summary",
            "source",
            "decision",
            "rejection_reason",
            "rejection_limit",
            "recording_capacity",
            "outstanding_segments",
        ],
    );
    fields.retain(|key, value| match value {
        Value::Object(_) => key == "summary",
        Value::Array(_) => false,
        _ => true,
    });
    fields.insert(OMITTED.into(), true.into());
    // An explanation is cut, but a part of a path or an address is worse than
    // none.
    let mut cut = fields.clone();
    loop {
        if let Some(line) = encode(&cut, limit) {
            return line;
        }
        let Some((key, text)) = longest_text(&cut) else {
            break;
        };
        if CAUSES.contains(&&*key) {
            let half = text.chars().take(text.chars().count() / 2);
            let half = half.collect::<String>().into();
            cut.insert(key, half);
        } else {
            cut.remove(&key);
        }
    }
    let cause = first_cause(&fields)
        .and_then(|(key, cause)| encode_with_text(minimal.clone(), key, cause, limit));
    cause
        .or_else(|| encode(&minimal, limit))
        .unwrap_or_else(|| name_only(&fields))
}

/// The value that takes the most space, if it is more than a word.
fn longest_text(fields: &Fields) -> Option<(String, String)> {
    const WORD_BYTES: usize = 32;
    fields
        .iter()
        .filter_map(|(key, value)| Some((key, value.as_str()?, json::line(value).len())))
        .filter(|&(key, _, length)| key != "event" && length > WORD_BYTES)
        .max_by_key(|&(_, _, length)| length)
        .map(|(key, text, _)| (key.clone(), text.to_owned()))
}

/// The keys of texts that explain a failure, the best one first.
const CAUSES: [&str; 6] = [
    "failure",
    "failure_cause",
    "error",
    "reason",
    "message",
    "error_description",
];

/// The text that explains a failure best, with its key.
fn first_cause(fields: &Fields) -> Option<(&'static str, &str)> {
    let text = |value: &'_ Value| value.as_str().is_some_and(|text| !text.is_empty());
    CAUSES
        .into_iter()
        .find_map(|key| {
            let value = fields.get(key).filter(|value| text(value))?;
            Some((key, value.as_str()?))
        })
        .or_else(|| {
            let loss = fields.get("losses")?.as_array()?.first()?.as_str()?;
            Some(("failure_cause", loss))
        })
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
        let line = shorten(&json::line(fields), limit);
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
        assert_eq!(short["failure_cause"].as_str().unwrap().len(), 256);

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
