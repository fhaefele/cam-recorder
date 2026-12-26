//! What `check` prints.

use super::{Comparison, Output};
use cam_recorder_budget::{Available, Budget};
use cam_recorder_config::{LoadedSession, TimingLimit};
use cam_recorder_events::{Outcome, Role, Style, json_document, one_line};
use cam_recorder_model::RunId;
use serde::{Serialize, Serializer, ser::SerializeStruct};
use serde_json::Value;
use std::{num::NonZeroU64, time::SystemTime};

pub(super) struct Report<'a> {
    pub session: &'a LoadedSession,
    pub comparisons: Vec<Comparison>,
    pub output: Output,
    pub resources: Resources,
}

pub(super) struct Resources {
    pub budget: Budget,
    pub available: Available,
}

#[derive(Serialize)]
struct Document<'a> {
    #[serde(flatten)]
    outcome: Outcome,
    operations: Operations,
    hardware_comparisons: &'a [Comparison],
    timing_checks: Vec<TimingCheck>,
    recording_resources: &'a Resources,
    output_access: Readiness,
    output_directory: String,
    will_create_directory: bool,
    retained_probe_path: Option<&'a str>,
    configuration_path: String,
    configuration_sha256: &'a str,
    resolved_configuration: Value,
}

#[derive(Serialize)]
struct Operations {
    record: Readiness,
}

#[derive(Serialize)]
struct Readiness {
    status: &'static str,
    reasons: Vec<String>,
}

impl Readiness {
    fn new(reasons: Vec<String>) -> Self {
        let status = if reasons.is_empty() {
            "ready"
        } else {
            "failed"
        };
        Self { status, reasons }
    }
}

/// A limit that is met, because a session that breaks one is refused before.
#[derive(Serialize)]
struct TimingCheck {
    name: String,
    expected: String,
    actual: f64,
    passed: bool,
    exclusive_maximum: f64,
    unit: &'static str,
}

impl From<TimingLimit> for TimingCheck {
    fn from(limit: TimingLimit) -> Self {
        Self {
            passed: limit.is_met(),
            expected: format!("< {:?}", limit.frame_period_us),
            actual: limit.actual_us,
            exclusive_maximum: limit.frame_period_us,
            name: limit.field,
            unit: "us",
        }
    }
}

impl Resources {
    /// Whether the memory for the buffers of every camera is known. If not, the
    /// peak is too low.
    fn is_complete(&self) -> bool {
        self.budget.unknown_buffer_counts.is_empty()
    }

    /// The sizes by their keys in the JSON document.
    fn bytes(&self) -> [(&'static str, u128); 12] {
        let Self { budget, available } = self;
        [
            ("completed_segment_bytes", budget.completed_segment_bytes),
            ("live_pre_trigger_bytes", budget.live_pre_trigger_bytes),
            ("acquisition_buffer_bytes", budget.acquisition_buffer_bytes),
            ("writer_overhead_bytes", budget.writer_overhead_bytes),
            ("safety_margin_bytes", budget.safety_margin_bytes),
            ("peak_memory_bytes", budget.peak_memory_bytes),
            ("available_memory_bytes", available.memory_bytes.into()),
            ("disk_artifact_bytes", budget.disk_artifact_bytes),
            ("free_disk_bytes", available.disk_bytes.into()),
            ("disk_total_bytes", budget.disk_total_bytes),
            ("process_overhead_bytes", budget.process_overhead_bytes),
            ("capture_working_bytes", budget.capture_working_bytes),
        ]
    }
}

impl Serialize for Resources {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let bytes = self.bytes();
        let mut fields = serializer.serialize_struct("Resources", bytes.len() + 1)?;
        for (key, count) in bytes {
            fields.serialize_field(key, &count)?;
        }
        fields.serialize_field("acquisition_buffer_bytes_complete", &self.is_complete())?;
        fields.end()
    }
}

impl Report<'_> {
    /// Hardware that does not fit matters more than a shortage, which may be gone
    /// with other hardware.
    pub fn outcome(&self) -> Outcome {
        if !self.hardware_fits() {
            Outcome::HardwareUnavailable
        } else if !self.reasons().is_empty() {
            Outcome::ResourcesUnavailable
        } else {
            Outcome::Ok
        }
    }

    fn hardware_fits(&self) -> bool {
        self.comparisons.iter().all(|comparison| comparison.passed)
    }

    /// Why the session cannot be recorded.
    fn reasons(&self) -> Vec<String> {
        let Resources { budget, available } = &self.resources;
        let shortages = budget.shortages(available);
        let mut reasons: Vec<_> = shortages.iter().map(ToString::to_string).collect();
        if !self.hardware_fits() {
            reasons.push(
                "configured hardware or camera capabilities do not support this session".into(),
            );
        } else if let Some(camera) = budget.unknown_buffer_counts.first() {
            reasons.push(format!("acquisition buffer count unavailable for {camera}"));
        }
        if shortages.is_empty()
            && let Err(error) = budget.pool_slots()
        {
            reasons.push(error.to_string());
        }
        reasons.extend(self.output.problem.clone());
        reasons
    }

    fn timing_checks(&self) -> Vec<TimingCheck> {
        let limits = self.session.session.settings().timing_limits();
        limits.into_iter().map(TimingCheck::from).collect()
    }

    pub fn json(&self) -> String {
        let session = &self.session.session;
        json_document(&Document {
            outcome: self.outcome(),
            operations: Operations {
                record: Readiness::new(self.reasons()),
            },
            hardware_comparisons: &self.comparisons,
            timing_checks: self.timing_checks(),
            recording_resources: &self.resources,
            output_access: Readiness::new(self.output.problem.iter().cloned().collect()),
            output_directory: session.directory().display().to_string(),
            will_create_directory: self.output.will_create,
            retained_probe_path: self.output.retained.as_deref(),
            configuration_path: self.session.path.display().to_string(),
            configuration_sha256: session.sha256(),
            resolved_configuration: serde_json::from_str(session.canonical_json())
                .expect("the canonical form of a session is JSON"),
        })
    }

    pub fn text(&self, verbose: bool, style: Style) -> String {
        let mut lines = self.summary(style);
        let mut paragraph = |heading: &str, content: Vec<String>| {
            if !content.is_empty() {
                lines.push(String::new());
                lines.push(style.paint(Role::Section, heading));
                lines.extend(content);
            }
        };
        let comparisons = self.comparisons.iter();
        let shown = comparisons.filter(|comparison| verbose || !comparison.passed);
        paragraph(
            "Hardware comparisons",
            shown
                .map(|item| {
                    let (expected, actual) = (describe(&item.expected), describe(&item.actual));
                    comparison_line(style, item.passed, &item.name, &expected, &actual)
                })
                .collect(),
        );
        if verbose {
            paragraph(
                "Timing constraints",
                self.timing_checks()
                    .iter()
                    .map(|item| {
                        let actual = format!("{:?}", item.actual);
                        comparison_line(style, item.passed, &item.name, &item.expected, &actual)
                    })
                    .collect(),
            );
            paragraph(
                "Resource estimates in bytes",
                self.resources
                    .bytes()
                    .iter()
                    .map(|(name, bytes)| format!("  {name}: {}", grouped(*bytes)))
                    .collect(),
            );
            lines.push(String::new());
            lines.extend(self.settings());
        }
        lines.join("\n") + "\n"
    }

    fn summary(&self, style: Style) -> Vec<String> {
        let settings = self.session.session.settings();
        let recording = &settings.recording;
        let Resources { budget, available } = &self.resources;
        let reasons = self.reasons();
        let verdict = |good: bool, text: &str| {
            let role = if good { Role::Success } else { Role::Error };
            style.paint(role, text)
        };
        let passed =
            |passed: usize, all: usize| verdict(passed == all, &format!("{passed}/{all} passed"));
        let timing = self.timing_checks();
        let output = &self.output;
        let directory = self.session.session.directory().display().to_string();
        let mut lines = vec![
            format!(
                "{}  {}",
                style.paint(Role::Section, "Recording readiness"),
                if reasons.is_empty() {
                    verdict(true, "READY")
                } else {
                    verdict(false, "NOT READY")
                }
            ),
            format!(
                "  Configuration: {}",
                one_line(&self.session.path.display().to_string())
            ),
            format!(
                "  Session: {} cameras at {:?} Hz  /  {} pre + {} post frames",
                settings.cameras.len(),
                settings.hardware.frame_rate_hz,
                recording.window.pre_trigger_frames(),
                recording.window.post_trigger_frames(),
            ),
            String::new(),
            format!(
                "  Hardware checks: {}",
                passed(
                    self.comparisons.iter().filter(|item| item.passed).count(),
                    self.comparisons.len()
                )
            ),
            format!(
                "  Timing checks: {}",
                passed(
                    timing.iter().filter(|item| item.passed).count(),
                    timing.len()
                )
            ),
            format!(
                "  Output access: {}  ({}){}",
                match output.problem {
                    None => verdict(true, "ready"),
                    Some(_) => verdict(false, "failed"),
                },
                one_line(&directory),
                if output.will_create {
                    "  record will create this directory"
                } else {
                    ""
                }
            ),
            String::new(),
            format!(
                "  Peak recording RAM: {}{} estimated / {} available",
                if self.resources.is_complete() {
                    ""
                } else {
                    "more than "
                },
                size(budget.peak_memory_bytes),
                size(available.memory_bytes.into())
            ),
            format!(
                "  Disk per recording: {} estimated / {} available",
                size(budget.disk_artifact_bytes),
                size(available.disk_bytes.into())
            ),
            format!(
                "  Minimum free disk: {} (up to {} {} in flight, including overhead)",
                size(budget.disk_total_bytes),
                recording.recording_capacity,
                if recording.recording_capacity == 1 {
                    "recording"
                } else {
                    "recordings"
                }
            ),
        ];
        let mark = verdict(false, "!");
        let reasons = reasons.iter();
        lines.extend(reasons.map(|reason| format!("  {mark} {}", one_line(reason))));
        if let Some(path) = &output.retained {
            lines.push(format!("  Retained probe: {}", one_line(path)));
        }
        lines
    }

    fn settings(&self) -> Vec<String> {
        let session = &self.session.session;
        let mut lines = vec![
            format!("Canonical SHA-256: {}", session.sha256()),
            format!("Resolved configuration: {}", session.canonical_json()),
        ];
        let run = RunId::from_bytes([0; 16]);
        if let Ok(stem) = session.recording_stem(SystemTime::now(), NonZeroU64::MIN, run) {
            lines.push(format!(
                "Example recording filename (illustrative): {stem}.h5"
            ));
        }
        lines
    }
}

fn comparison_line(style: Style, passed: bool, name: &str, expected: &str, actual: &str) -> String {
    let result = if passed {
        style.paint(Role::Success, "PASS")
    } else {
        style.paint(Role::Error, "FAIL")
    };
    let line = format!("{name}  (expected {expected}, found {actual})");
    format!("  {result}  {}", one_line(&line))
}

/// A value as people write it. An object with limits is a range.
fn describe(value: &Value) -> String {
    match value {
        Value::Null => "nothing".into(),
        Value::String(text) => text.clone(),
        Value::Array(items) if items.is_empty() => "none".into(),
        Value::Array(items) => {
            let items: Vec<_> = items.iter().map(describe).collect();
            items.join(", ")
        }
        Value::Object(fields) => {
            let limit = |key| fields.get(key).filter(|limit| !limit.is_null());
            match (limit("minimum"), limit("maximum"), limit("increment")) {
                (Some(minimum), Some(maximum), None) => format!("{minimum} to {maximum}"),
                (Some(minimum), Some(maximum), Some(step)) => {
                    format!("{minimum} to {maximum}, step {step}")
                }
                _ => value.to_string(),
            }
        }
        Value::Bool(_) | Value::Number(_) => value.to_string(),
    }
}

/// A size with one decimal, such as `4.6 GiB`.
fn size(bytes: u128) -> String {
    const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut unit = 0;
    let mut scale = 1024_u128;
    while unit + 1 < UNITS.len() && bytes / scale >= 1024 {
        unit += 1;
        scale *= 1024;
    }
    // Rounded to the nearest tenth. A session can ask for absurd sizes.
    let tenths = bytes.saturating_mul(10).saturating_add(scale / 2) / scale;
    format!("{}.{} {}", grouped(tenths / 10), tenths % 10, UNITS[unit])
}

/// Digits in groups of three, such as `4,924,112,896`.
fn grouped(number: u128) -> String {
    let digits = number.to_string();
    let mut text = String::with_capacity(digits.len() * 4 / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sizes_are_short_and_never_overflow() {
        for (bytes, text) in [
            (0, "0 B"),
            (1023, "1023 B"),
            (1024, "1.0 KiB"),
            (1536 * 1024, "1.5 MiB"),
            (4_924_112_896, "4.6 GiB"),
            (1 << 53, "8,192.0 TiB"),
        ] {
            assert_eq!(size(bytes), text);
        }
        assert!(size(u128::MAX).ends_with(" TiB"));
        assert_eq!(grouped(4_924_112_896), "4,924,112,896");
        assert_eq!(grouped(100), "100");
    }

    #[test]
    fn values_read_like_text() {
        for (value, text) in [
            (json!([]), "none"),
            (json!(["Mono8", "Mono12"]), "Mono8, Mono12"),
            (
                json!({"minimum": 1.0, "maximum": 50.0, "increment": null}),
                "1.0 to 50.0",
            ),
            (
                json!({"minimum": 4, "maximum": 64, "increment": 4}),
                "4 to 64, step 4",
            ),
            (json!({"maximum": 64}), "{\"maximum\":64}"),
            (json!(null), "nothing"),
        ] {
            assert_eq!(describe(&value), text);
        }
    }
}
