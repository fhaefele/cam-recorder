//! The report as text for people.

use super::Report;
use crate::{Attributes, Camera, CompletionState, Contents, Counts, Recording, Value};
use std::fmt::Write;

const UNAVAILABLE: &str = "unavailable";

pub(super) fn lines(report: &Report) -> Vec<String> {
    let mut lines = vec![format!(
        "Recording artifact: {}",
        safe(&report.path.display().to_string())
    )];
    match &report.opened {
        Ok(recording) => describe(recording, &mut lines),
        Err(error) => lines.push(format!("  File size: {} bytes", optional(error.file_bytes))),
    }
    let mut diagnostics = |label: &str, texts: Vec<String>, omitted| {
        lines.extend(
            texts
                .iter()
                .map(|text| format!("  {label}: {}", safe(text))),
        );
        if omitted > 0 {
            lines.push(format!("  {label}: {omitted} more are not shown"));
        }
    };
    let findings = report
        .opened
        .as_ref()
        .ok()
        .map(|recording| recording.findings());
    let omitted_errors = findings.map_or(0, |findings| findings.omitted_errors());
    let omitted_notes = findings.map_or(0, |findings| findings.omitted_notes());
    diagnostics("Error", report.errors(), omitted_errors);
    diagnostics("Warning", report.warnings(), omitted_notes);
    lines.push(
        "Metadata inspection only; image payloads/checksums and physical exposure \
         alignment were not verified."
            .into(),
    );
    lines
}

fn describe(recording: &Recording, lines: &mut Vec<String>) {
    let contents = recording.contents();
    let is_complete = contents.completion_state() == Some(CompletionState::Complete);
    let publication = if is_complete && !recording.is_published() {
        " (not published)"
    } else {
        ""
    };
    let file_bytes = recording.file_bytes();
    let recording = &contents.recording;
    let configuration = &contents.configuration.attributes;
    let mut line = |text: String| lines.push(format!("  {text}"));
    line(format!(
        "publication={}{publication}; capture complete={}; valid={}",
        one(recording, "completion_state"),
        one(recording, "capture_complete"),
        one(recording, "valid")
    ));
    if recording
        .text("failure_cause")
        .is_some_and(|cause| !cause.is_empty())
    {
        line(format!(
            "Capture failure: {}",
            one(recording, "failure_cause")
        ));
    }
    line(format!(
        "Configuration: revision {}; configured FPS {}; pre/post {}/{} frames",
        one(configuration, "configuration_revision"),
        one(configuration, "fps"),
        one(configuration, "pre_trigger_frames"),
        one(configuration, "post_trigger_frames")
    ));
    line(format!("File size: {file_bytes} bytes"));
    line(format!(
        "Applied SHA-256: {}",
        one(configuration, "configuration_sha256")
    ));
    line(format!(
        "Requested SHA-256: {}",
        one(configuration, "requested_configuration_sha256")
    ));

    let nothing = Default::default();
    let trigger = contents.trigger.as_ref().unwrap_or(&nothing);
    let of_trigger = |name| one(&trigger.attributes, name);
    line(format!(
        "Trigger: logical position {}; request source {}; input {}",
        one(configuration, "pre_trigger_frames"),
        of_trigger("request_source"),
        of_trigger("configured_input")
    ));
    line(format!(
        "Host timing (ns): request={}; boundary committed={}",
        of_trigger("request_detected_ns"),
        of_trigger("boundary_committed_ns")
    ));
    line(format!(
        "Acknowledgement command brackets (host ns): high=[{}, {}]; low=[{}, {}]; \
         startup route validated={}",
        of_trigger("acknowledgement_high_started_ns"),
        of_trigger("acknowledgement_high_completed_ns"),
        of_trigger("acknowledgement_low_started_ns"),
        of_trigger("acknowledgement_low_completed_ns"),
        of_trigger("acknowledgement_route_startup_validated")
    ));
    line(format!(
        "Last pre-boundary frame IDs: hardware {}; frames {}",
        list(trigger.boundary_cameras.as_deref(), |id| quoted(id)),
        list(trigger.boundary_frame_ids.as_deref(), u64::to_string)
    ));
    let failure = trigger.attributes.text("acknowledgement_failure");
    if failure.is_some_and(|failure| !failure.is_empty()) {
        line(format!(
            "Acknowledgement failure: {}",
            of_trigger("acknowledgement_failure")
        ));
    }
    line(format!(
        "Rejected requests attached to artifact: {}; reasons {}",
        optional(contents.rejections.count),
        counted(contents.rejections.by_reason.as_ref())
    ));
    let evidence = contents.evidence.as_deref();
    let kinds = evidence.map(|entries| super::count_values(entries, "kind"));
    line(format!(
        "Integrity evidence: {} entries; kinds {}",
        optional(contents.evidence_count()),
        counted(kinds.as_ref())
    ));
    for camera in &contents.cameras {
        describe_camera(camera, contents, &mut line);
    }
    match contents.losses.as_deref() {
        None => line(format!("Loss descriptions: {UNAVAILABLE}")),
        Some([]) => line("Loss descriptions: none recorded".into()),
        Some(losses) => losses
            .iter()
            .for_each(|loss| line(format!("Loss: {}", safe(loss)))),
    }
}

fn describe_camera(camera: &Camera, contents: &Contents, line: &mut impl FnMut(String)) {
    let nothing = Attributes::default();
    let settings = camera.settings.as_ref().unwrap_or(&nothing);
    let timing = camera.timing.as_ref().unwrap_or(&nothing);
    let images = camera.stored_images.as_ref();
    line(format!(
        "{} (hardware {}): {} stored frames; shape [H,W] {}; {} ({} meaningful bits, {})",
        safe(&camera.group),
        optional(camera.hardware_id.as_deref().map(safe)),
        optional(images.map(|images| images.count)),
        optional(images.map(|images| format!("[{}, {}]", images.height, images.width))),
        one(settings, "pixel_format"),
        one(settings, "bit_depth"),
        optional(images.map(|images| &images.sample_type))
    ));
    line(format!(
        "  Settings: ROI {}; exposure {} us; gain {} dB; black level {}; gamma {}",
        one(settings, "roi"),
        one(settings, "exposure_time_us"),
        one(settings, "gain_db"),
        one(settings, "black_level"),
        one(settings, "gamma")
    ));
    let orientation = camera.stored_orientation.as_ref();
    line(format!(
        "  Reversal: horizontal={}, vertical={}; orientation {} degrees",
        one(settings, "reverse_horizontal"),
        one(settings, "reverse_vertical"),
        optional(orientation.map(|degrees| safe(&degrees.to_string())))
    ));
    let derived = camera.derived_counts(&contents.configuration);
    line(format!(
        "  Retained observations: pre={}; post={}; expected total={}",
        optional(derived.map(|counts| counts.pre_trigger_observations)),
        optional(derived.map(|counts| counts.post_trigger_observations)),
        optional(derived.map(|counts| counts.expected_observations))
    ));
    let observations = &camera.observations;
    line(format!(
        "  Observations: {}; statuses {}",
        optional(observations.count),
        counted(observations.by_status.as_ref())
    ));
    line(format!(
        "  FPS: configured={}; observed={}; receive={}; segment={}; clock={}",
        one(timing, "configured_rate_hz"),
        one(timing, "observed_rate_hz"),
        one(timing, "receive_rate_hz"),
        one(timing, "segment_rate_hz"),
        one(timing, "clock_source")
    ));
    line(format!(
        "  Frame ID source: {}",
        optional(camera.frame_id_source.as_deref().map(safe))
    ));
    if let Some(clocks) = &observations.device_clock_sources {
        line(format!("  Device clocks: {}", counted(Some(clocks))));
    }
    if let Some(clocks) = &observations.clock_sources {
        line(format!("  Observation clocks: {}", counted(Some(clocks))));
    }
    let accounting = camera.accounting.as_ref().map(|counters| {
        let shown =
            |(name, value): (&str, Option<&Value>)| format!("{}={}", safe(name), shown(value));
        let counters: Vec<_> = counters.iter().map(shown).collect();
        if counters.is_empty() {
            "none recorded".into()
        } else {
            counters.join(", ")
        }
    });
    line(format!("  Accounting: {}", optional(accounting)));
}

fn one(attributes: &Attributes, name: &str) -> String {
    shown(attributes.get(name))
}

fn shown(value: Option<&Value>) -> String {
    match value {
        None => UNAVAILABLE.into(),
        Some(Value::Boolean(true)) => "yes".into(),
        Some(Value::Boolean(false)) => "no".into(),
        Some(Value::Float(value)) if !value.is_finite() => UNAVAILABLE.into(),
        Some(Value::Text(text)) if text.is_empty() => UNAVAILABLE.into(),
        Some(Value::Text(text)) => safe(text),
        Some(Value::List(values)) => list(Some(values), in_list),
        Some(value) => in_list(value),
    }
}

fn in_list(value: &Value) -> String {
    match value {
        Value::Boolean(value) => value.to_string(),
        Value::Integer(value) => value.to_string(),
        // Shows that this is not an integer, as in `100.0`.
        Value::Float(value) => format!("{value:?}"),
        Value::Text(text) => quoted(text),
        Value::List(values) => list(Some(values), in_list),
    }
}

fn quoted(text: &str) -> String {
    format!(
        "\"{}\"",
        safe(&text.replace('\\', "\\\\").replace('"', "\\\""))
    )
}

fn list<T>(values: Option<&[T]>, show: impl Fn(&T) -> String) -> String {
    optional(values.map(|values| {
        let values: Vec<_> = values.iter().map(show).collect();
        format!("[{}]", values.join(", "))
    }))
}

fn optional(value: Option<impl ToString>) -> String {
    value.map_or(UNAVAILABLE.into(), |value| value.to_string())
}

fn counted(counts: Option<&Counts>) -> String {
    optional(counts.map(|counts| {
        if counts.is_empty() {
            return "none recorded".to_owned();
        }
        let show = |(text, count): (&String, &u64)| {
            let text = if text.is_empty() {
                UNAVAILABLE.into()
            } else {
                safe(text)
            };
            format!("{text}={count}")
        };
        counts.iter().map(show).collect::<Vec<_>>().join(", ")
    }))
}

/// Escapes what would control a terminal or reorder what it shows. Text and
/// names from a file can contain that.
pub fn safe(text: &str) -> String {
    let mut safe = String::with_capacity(text.len());
    for character in text.chars() {
        if character.is_control() || is_invisible_format(character) {
            // Writing to a string cannot fail.
            let _ = write!(safe, "{}", character.escape_unicode());
        } else {
            safe.push(character);
        }
    }
    safe
}

/// The characters of the Unicode category Cf.
fn is_invisible_format(character: char) -> bool {
    matches!(
        character,
        '\u{ad}'
            | '\u{600}'..='\u{605}'
            | '\u{61c}'
            | '\u{6dd}'
            | '\u{70f}'
            | '\u{890}'..='\u{891}'
            | '\u{8e2}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{110bd}'
            | '\u{110cd}'
            | '\u{13430}'..='\u{1343f}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0000}'..='\u{e007f}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_from_a_file_cannot_control_the_terminal() {
        assert_eq!(
            safe("måling \u{1b}[2J\r\n\u{202e}x\u{9b}"),
            "måling \\u{1b}[2J\\u{d}\\u{a}\\u{202e}x\\u{9b}"
        );
        assert_eq!(quoted("a\"\\\n"), "\"a\\\"\\\\\\u{a}\"");
    }
}
