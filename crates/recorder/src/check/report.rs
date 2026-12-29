//! What `check` prints.

use super::{Comparison, Output, required::not_compared};
use crate::{cameras::unsafe_outputs, session::Message};
use cam_recorder_budget::{
    Available, Budget, EstimateTooLarge, MeasureError, Shortage, System, unknown_buffer_counts,
};
use cam_recorder_config::{LoadedSession, Settings, TimingLimit};
use cam_recorder_events::{Failure, Outcome, Role, Style, error_text, json_document, one_line};
use cam_recorder_model::RunId;
use serde::{Serialize, Serializer, ser::SerializeStruct};
use serde_json::Value;
use std::{collections::BTreeMap, num::NonZeroU64, path::PathBuf, time::SystemTime};

pub(super) struct Report<'a> {
    pub session: &'a LoadedSession,
    pub comparisons: Vec<Comparison>,
    /// Why no camera can be started with these settings, whatever is connected.
    pub broken_timing: Option<Failure>,
    /// Why the search failed, even if it reported cameras before failing.
    pub search_failure: Option<Failure>,
    /// Why outputs of the frame grabber may still be on.
    pub outputs: Option<String>,
    pub output: Output,
    pub resources: Resources,
}

/// What a session needs and what the machine has.
///
/// Something that cannot be found out is one reason among others why the session
/// cannot be recorded. The rest of the report still helps.
pub(super) struct Resources {
    budget: Result<Budget, EstimateTooLarge>,
    preview_warning: Option<String>,
    player_warning: Option<String>,
    /// Hardware IDs of the cameras whose number of buffers is unknown.
    unknown_buffer_counts: Vec<String>,
    memory_bytes: Result<u64, MeasureError>,
    disk_bytes: Result<u64, MeasureError>,
    file_size_limit: Option<u64>,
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
    /// Where every command has the reason why it could not do its work.
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<Message<'a>>,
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
    /// `directory` is where the recordings would go, or its nearest parent that
    /// exists, or why that is not known.
    pub fn new(
        settings: &Settings,
        buffer_counts: &BTreeMap<String, u64>,
        system: &impl System,
        directory: Result<PathBuf, MeasureError>,
        file_size_limit: Option<u64>,
        headroom: impl Fn() -> std::io::Result<u64>,
    ) -> Self {
        let memory_bytes = Available::measure_memory(system);
        let mut budget = Budget::new(settings, buffer_counts);
        let (preview_warning, player_warning) = match (&mut budget, &memory_bytes) {
            (Ok(budget), Ok(bytes)) => budget.fit_web(*bytes, headroom),
            _ => (None, None),
        };
        Self {
            budget,
            preview_warning,
            player_warning,
            unknown_buffer_counts: unknown_buffer_counts(settings, buffer_counts),
            memory_bytes,
            disk_bytes: directory.and_then(|path| Available::measure_disk(system, &path)),
            file_size_limit,
        }
    }

    /// Whether the memory for the buffers of every camera is known. If not, the
    /// peak is too low.
    fn is_complete(&self) -> bool {
        self.budget.is_ok() && self.unknown_buffer_counts.is_empty()
    }

    /// What the machine has too little of, what is not known about it, and what
    /// no machine can have. None of them hides another.
    fn shortages(&self) -> Vec<String> {
        let budget = self.budget.as_ref().ok();
        let shortage = |available: &Result<u64, MeasureError>, compare: Compare| match available {
            Ok(bytes) => budget
                .and_then(|budget| compare(budget, *bytes))
                .map(|shortage| shortage.to_string()),
            Err(error) => Some(error_text(error)),
        };
        type Compare = fn(&Budget, u64) -> Option<Shortage>;
        [
            self.budget.as_ref().err().map(|error| error_text(error)),
            shortage(&self.memory_bytes, Budget::memory_shortage),
            shortage(&self.disk_bytes, Budget::disk_shortage),
            self.file_size_limit
                .and_then(|limit| Some(budget?.file_size_shortage(limit)?.to_string())),
            budget.and_then(|budget| Some(budget.pool_slots().err()?.to_string())),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    /// The sizes by their keys in the JSON document, as far as they are known.
    fn bytes(&self) -> [(&'static str, Option<u128>); 14] {
        let needed = |bytes: fn(&Budget) -> u128| self.budget.as_ref().ok().map(bytes);
        let present = |bytes: &Result<u64, _>| bytes.as_ref().ok().map(|&bytes| bytes.into());
        [
            (
                "completed_segment_bytes",
                needed(|budget| budget.completed_segment_bytes),
            ),
            (
                "live_pre_trigger_bytes",
                needed(|budget| budget.live_pre_trigger_bytes),
            ),
            (
                "acquisition_buffer_bytes",
                needed(|budget| budget.acquisition_buffer_bytes),
            ),
            (
                "writer_overhead_bytes",
                needed(|budget| budget.writer_overhead_bytes),
            ),
            (
                "preview_worker_bytes",
                needed(|budget| budget.preview_worker_bytes),
            ),
            ("player_bytes", needed(|budget| budget.player_bytes)),
            (
                "safety_margin_bytes",
                needed(|budget| budget.safety_margin_bytes),
            ),
            (
                "peak_memory_bytes",
                needed(|budget| budget.peak_memory_bytes),
            ),
            ("available_memory_bytes", present(&self.memory_bytes)),
            (
                "disk_artifact_bytes",
                needed(|budget| budget.disk_artifact_bytes),
            ),
            ("free_disk_bytes", present(&self.disk_bytes)),
            ("disk_total_bytes", needed(|budget| budget.disk_total_bytes)),
            (
                "process_overhead_bytes",
                needed(|budget| budget.process_overhead_bytes),
            ),
            (
                "capture_working_bytes",
                needed(|budget| budget.capture_working_bytes),
            ),
        ]
    }

    /// The same sizes for people.
    fn size(&self, key: &str) -> String {
        let bytes = self.bytes().into_iter().find(|(own, _)| *own == key);
        match bytes.and_then(|(_, bytes)| bytes) {
            Some(bytes) => size(bytes),
            None => "unknown".into(),
        }
    }
}

impl Serialize for Resources {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let bytes = self.bytes();
        let mut fields = serializer.serialize_struct("Resources", bytes.len() + 4)?;
        for (key, count) in bytes {
            fields.serialize_field(key, &count)?;
        }
        fields.serialize_field("acquisition_buffer_bytes_complete", &self.is_complete())?;
        let cpu = self
            .budget
            .as_ref()
            .ok()
            .map(|b| b.preview_worker_cpu_percent);
        fields.serialize_field("preview_worker_cpu_percent", &cpu)?;
        fields.serialize_field("preview_warning", &self.preview_warning)?;
        fields.serialize_field("player_warning", &self.player_warning)?;
        fields.end()
    }
}

impl Report<'_> {
    /// Settings that nothing can use matter most. Hardware that does not fit
    /// matters more than a shortage, which may be gone with other hardware.
    pub fn outcome(&self) -> Outcome {
        if let Some(failure) = self.failure() {
            failure.outcome
        } else if !self.hardware_fits() {
            Outcome::HardwareUnavailable
        } else if !self.reasons().is_empty() {
            Outcome::ResourcesUnavailable
        } else {
            Outcome::Ok
        }
    }

    /// What every other command would report instead of its work.
    pub fn failure(&self) -> Option<&Failure> {
        self.broken_timing.as_ref().or(self.search_failure.as_ref())
    }

    /// What has to be said beside the report, which can go to a file that nobody reads.
    pub fn problem(&self) -> Option<Failure> {
        let Some(timing) = &self.broken_timing else {
            // A search that failed names the outputs itself.
            let outputs = self.outputs.clone().map(unsafe_outputs);
            return self.search_failure.clone().or(outputs);
        };
        let mut problem = timing.clone();
        let search = self.search_failure.as_ref().map(ToString::to_string);
        let reasons = problem.reason.into_iter().chain(search);
        let reasons: Vec<_> = reasons.chain(self.outputs.clone()).collect();
        problem.reason = (!reasons.is_empty()).then(|| reasons.join("; "));
        Some(problem)
    }

    fn hardware_fits(&self) -> bool {
        self.search_failure.is_none()
            && self.outputs.is_none()
            && self.comparisons.iter().all(|comparison| comparison.passed)
            && self.not_compared().is_empty()
    }

    fn not_compared(&self) -> Vec<String> {
        not_compared(self.session.session.settings(), &self.comparisons)
    }

    /// Why the session cannot be recorded.
    fn reasons(&self) -> Vec<String> {
        let timing = self.session.session.settings().timing_errors();
        let mut reasons: Vec<_> = timing.iter().map(ToString::to_string).collect();
        reasons.extend(self.outputs.clone());
        reasons.extend(self.resources.shortages());
        if let Some(failure) = &self.search_failure {
            reasons.push(failure.to_string());
        }
        if self.search_failure.is_none() || !self.comparisons.is_empty() {
            reasons.extend(self.misfits());
        }
        reasons.extend(self.output.problem.clone());
        reasons
    }

    /// What the hardware that was found lacks.
    fn misfits(&self) -> Vec<String> {
        let mut reasons = Vec::new();
        if !self.comparisons.iter().all(|comparison| comparison.passed) {
            reasons.push(
                "configured hardware or camera capabilities do not support this session".into(),
            );
            reasons.extend(self.notes(false));
        }
        let unknown = self.not_compared();
        if !unknown.is_empty() {
            reasons.push(format!(
                "not compared with the connected hardware: {}",
                unknown.join(", ")
            ));
        }
        let cameras = &self.resources.unknown_buffer_counts;
        reasons.extend(
            cameras
                .iter()
                .map(|camera| format!("acquisition buffer count unavailable for {camera}")),
        );
        reasons
    }

    /// Those of the comparisons that failed, or of the others.
    fn notes(&self, passed: bool) -> impl Iterator<Item = String> {
        let comparisons = self.comparisons.iter();
        let comparisons = comparisons.filter(move |comparison| comparison.passed == passed);
        comparisons.filter_map(|comparison| comparison.note.clone())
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
            error: self.failure().map(Message::of),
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
                    let actual = if item.estimated {
                        format!("{actual}, estimated")
                    } else {
                        actual
                    };
                    comparison_line(style, item.passed, &item.name, &expected, &actual)
                })
                .collect(),
        );
        paragraph(
            "Timing constraints",
            self.timing_checks()
                .iter()
                .filter(|item| verbose || !item.passed)
                .map(|item| {
                    let actual = format!("{:?}", item.actual);
                    comparison_line(style, item.passed, &item.name, &item.expected, &actual)
                })
                .collect(),
        );
        if verbose {
            paragraph(
                "Resource estimates in bytes",
                self.resources
                    .bytes()
                    .iter()
                    .map(|(name, bytes)| {
                        let bytes = bytes.map_or_else(|| "unknown".into(), grouped);
                        format!("  {name}: {bytes}")
                    })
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
        let resources = &self.resources;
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
                if self.search_failure.is_some() && self.comparisons.is_empty() {
                    verdict(false, "not possible")
                } else {
                    passed(
                        self.comparisons.iter().filter(|item| item.passed).count(),
                        self.comparisons.len() + self.not_compared().len(),
                    )
                }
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
                // Without the buffers of every camera this is not all.
                if resources.budget.is_ok() && !resources.is_complete() {
                    "more than "
                } else {
                    ""
                },
                resources.size("peak_memory_bytes"),
                resources.size("available_memory_bytes")
            ),
            format!(
                "  Disk per recording: {} estimated / {} available",
                resources.size("disk_artifact_bytes"),
                resources.size("free_disk_bytes")
            ),
            format!(
                "  Minimum free disk: {} (up to {} {} in flight, including overhead)",
                resources.size("disk_total_bytes"),
                recording.recording_capacity,
                if recording.recording_capacity == 1 {
                    "recording"
                } else {
                    "recordings"
                }
            ),
        ];
        if let Some(warning) = &resources.preview_warning {
            lines.push(format!("  Warning: {warning}"));
        } else if let Ok(budget) = &resources.budget
            && budget.preview_worker_bytes > 0
        {
            lines.push(format!(
                "  Preview image worker: {}, up to {}% of one processor",
                resources.size("preview_worker_bytes"),
                budget.preview_worker_cpu_percent
            ));
        }
        if let Some(warning) = &resources.player_warning {
            lines.push(format!("  Warning: {warning}"));
        } else if let Ok(budget) = &resources.budget
            && budget.player_bytes > 0
        {
            lines.push(format!("  Player: {}", resources.size("player_bytes")));
        }
        let mark = verdict(false, "!");
        let reasons = reasons.iter();
        lines.extend(reasons.map(|reason| format!("  {mark} {}", one_line(reason))));
        let notes = self.notes(true);
        lines.extend(notes.map(|note| format!("  Note: {}", one_line(&note))));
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
                (None, Some(maximum), None) => format!("at most {maximum}"),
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
    use crate::check::required_comparisons;
    use cam_recorder_events::ColorChoice;
    use serde_json::json;
    use std::{fs, io, path::Path};

    const LEFT: &str = "camera1.hardware_id";

    struct Machine {
        memory: Option<u64>,
        disk: Option<u64>,
    }

    impl System for Machine {
        fn available_memory_bytes(&self) -> io::Result<u64> {
            self.memory.ok_or_else(|| io::Error::other("no such file"))
        }

        fn free_disk_bytes(&self, _: &Path) -> io::Result<u64> {
            self.disk
                .ok_or_else(|| io::Error::other("it is mounted read-only"))
        }
    }

    fn session(region: &str) -> LoadedSession {
        session_with(region, 1)
    }

    fn session_with(region: &str, recording_capacity: u64) -> LoadedSession {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.toml");
        let content = format!(
            "schema_version = 2\n\
             [hardware]\nboard_serial = \"board-7\"\nframe_rate_hz = 125\npulse_width_us = 12\n\
             [camera]\nroi = {region}\n[camera1]\nhardware_id = \"cam-left\"\n\
             [camera2]\nhardware_id = \"cam-right\"\n\
             [recording]\ndirectory = \"recordings\"\nkeyboard_enabled = false\n\
             pre_trigger_frames = 40\npost_trigger_frames = 85\n\
             recording_capacity = {recording_capacity}\n"
        );
        fs::write(&path, content).unwrap();
        cam_recorder_config::load(&path).unwrap()
    }

    fn report<'a>(session: &'a LoadedSession, machine: &Machine, connected: bool) -> Report<'a> {
        let counts = ["cam-left", "cam-right"].map(|id| (id.to_owned(), 10));
        let settings = session.session.settings();
        Report {
            session,
            comparisons: required_comparisons(settings)
                .into_iter()
                .filter(|name| connected || !name.starts_with("camera1.") || name == LEFT)
                .map(|name| {
                    let passed = connected || name != LEFT;
                    Comparison::new(name, json!("synthetic"), json!([]), passed)
                })
                .collect(),
            broken_timing: None,
            search_failure: None,
            outputs: None,
            output: Output {
                will_create: false,
                problem: Some("Cannot prepare /syn/recordings".into()),
                retained: None,
            },
            resources: Resources::new(
                settings,
                &counts.into(),
                machine,
                Ok("/syn".into()),
                None,
                || Ok(u64::MAX),
            ),
        }
    }

    fn plain() -> Style {
        Style::for_stream(ColorChoice::Never, &io::stdout())
    }

    #[test]
    fn a_measurement_that_fails_is_a_reason_in_a_complete_report() {
        let session = session("[16, 32, 800, 600]");
        let read_only = Machine {
            memory: Some(1 << 40),
            disk: None,
        };
        let missing = report(&session, &read_only, false);
        assert_eq!(missing.outcome(), Outcome::HardwareUnavailable);
        let reasons = [
            "Cannot measure free disk space at /syn: it is mounted read-only",
            "configured hardware or camera capabilities do not support this session",
            "Cannot prepare /syn/recordings",
        ];
        assert_eq!(missing.reasons(), reasons);
        let document: Value = serde_json::from_str(&missing.json()).unwrap();
        assert_eq!(document["operations"]["record"]["reasons"], json!(reasons));
        let passed = |comparison: &&Value| comparison["passed"] == false;
        let comparisons = document["hardware_comparisons"].as_array().unwrap();
        assert_eq!(comparisons.iter().filter(passed).count(), 1);
        let resources = &document["recording_resources"];
        assert_eq!(resources["free_disk_bytes"], Value::Null);
        assert_eq!(resources["available_memory_bytes"], 1_u64 << 40);
        assert_eq!(resources["completed_segment_bytes"], 120_000_000);
        let text = missing.text(true, plain());
        assert!(text.contains("  Disk per recording: 114.4 MiB estimated / unknown available\n"));
        assert!(text.contains("  free_disk_bytes: unknown\n"));

        let blind = Machine {
            memory: None,
            disk: None,
        };
        let connected = report(&session, &blind, true);
        assert_eq!(connected.outcome(), Outcome::ResourcesUnavailable);
        assert_eq!(connected.reasons().len(), 3);
        assert_eq!(
            connected.reasons()[0],
            "Cannot measure available memory: no such file"
        );
    }

    #[test]
    fn check_warns_when_only_the_preview_does_not_fit() {
        let session = session("[16, 32, 800, 600]");
        let machine = Machine {
            memory: Some(1500 << 20),
            disk: Some(1 << 40),
        };
        let mut report = report(&session, &machine, true);
        report.output.problem = None;
        assert_eq!(report.outcome(), Outcome::Ok);
        assert!(report.text(false, plain()).contains("preview unavailable"));
        let doc: Value = serde_json::from_str(&report.json()).unwrap();
        let resources = &doc["recording_resources"];
        assert_eq!(resources["preview_worker_bytes"], 0);
        assert_eq!(resources["player_bytes"], 0);
        assert_eq!(resources["player_warning"], Value::Null);
        assert!(
            resources["preview_warning"]
                .as_str()
                .unwrap()
                .contains("memory")
        );
    }

    #[test]
    fn only_the_player_is_optional_when_live_fits() {
        let session = session("[16, 32, 800, 600]");
        for (memory, fits) in [(2_u64 << 30, false), (4_u64 << 30, true)] {
            let machine = Machine {
                memory: Some(memory),
                disk: Some(1 << 40),
            };
            let mut report = report(&session, &machine, true);
            report.output.problem = None;
            assert_eq!(report.outcome(), Outcome::Ok);
            let text = report.text(false, plain());
            assert!(text.contains("Preview image worker"));
            let doc: Value = serde_json::from_str(&report.json()).unwrap();
            let resources = &doc["recording_resources"];
            assert_eq!(resources["preview_worker_bytes"], 512 << 20);
            assert_eq!(resources["preview_warning"], Value::Null);
            if fits {
                assert_eq!(resources["player_bytes"], 2_u64 << 30);
                assert_eq!(resources["player_warning"], Value::Null);
                assert!(text.contains("Player: 2.0 GiB"));
            } else {
                assert_eq!(resources["player_bytes"], 0);
                let warning = resources["player_warning"].as_str().unwrap();
                assert!(warning.contains("Player unavailable"));
                assert!(text.contains(warning));
            }
        }
    }

    #[test]
    fn hardware_that_nobody_compared_is_not_ready() {
        let session = session("[16, 32, 800, 600]");
        let ample = Machine {
            memory: Some(1 << 40),
            disk: Some(1 << 40),
        };
        let mut report = report(&session, &ample, true);
        report.output.problem = None;
        assert_eq!(report.outcome(), Outcome::Ok);
        assert_eq!(report.comparisons.len(), 6 + 2 * 23);
        let text = report.text(false, plain());
        assert!(text.contains("  Hardware checks: 52/52 passed\n"), "{text}");

        let all = std::mem::take(&mut report.comparisons);
        assert_eq!(report.outcome(), Outcome::HardwareUnavailable);
        let reason = "not compared with the connected hardware: \
                      hardware.board_serial, camera1.hardware_id, camera2.hardware_id";
        assert_eq!(report.reasons(), [reason]);
        let document: Value = serde_json::from_str(&report.json()).unwrap();
        assert_eq!(document["operations"]["record"]["status"], "failed");
        assert!(report.text(false, plain()).contains(": 0/3 passed\n"));

        for missing in 0..all.len() {
            report.comparisons = all.clone();
            let missing = report.comparisons.remove(missing).name;
            assert_eq!(report.outcome(), Outcome::HardwareUnavailable, "{missing}");
            assert!(report.reasons()[0].contains(&missing), "{missing}");
        }
    }

    #[test]
    fn no_reason_hides_another() {
        // 5 billion images do not fit into one pool, whatever the machine has.
        let session = session_with("[16, 32, 800, 600]", 40_000_000);
        let machine = Machine {
            memory: Some(u64::MAX),
            disk: None,
        };
        let mut report = report(&session, &machine, false);
        let settings = session.session.settings();
        let disk = Ok("/syn".into());
        report.resources = Resources::new(settings, &BTreeMap::new(), &machine, disk, None, || {
            Ok(u64::MAX)
        });
        let reasons = report.reasons();
        for (reason, part) in reasons.iter().zip([
            "Cannot measure free disk space at /syn",
            "more than one image pool can hold",
            "do not support this session",
            "acquisition buffer count unavailable for cam-left",
            "acquisition buffer count unavailable for cam-right",
            "Cannot prepare /syn/recordings",
        ]) {
            assert!(reason.contains(part), "{reason}");
        }
        assert_eq!(reasons.len(), 6);
    }

    #[test]
    fn a_session_too_large_to_count_still_gets_a_report() {
        let session = session("[0, 0, 4611686018427387904, 4611686018427387904]");
        let machine = Machine {
            memory: Some(5),
            disk: Some(6),
        };
        let mut report = report(&session, &machine, false);
        assert_eq!(report.outcome(), Outcome::HardwareUnavailable);
        assert!(report.reasons()[0].contains("more memory than any system can address"));
        // It does not hide what else is unknown.
        let counts = BTreeMap::from([("cam-left".into(), 0), ("cam-right".into(), 4)]);
        let settings = session.session.settings();
        report.resources =
            Resources::new(settings, &counts, &machine, Ok("/syn".into()), None, || {
                Ok(u64::MAX)
            });
        let reasons = report.reasons();
        let unknown = reasons
            .iter()
            .filter(|reason| reason.contains("buffer count"));
        let expected = ["acquisition buffer count unavailable for cam-left"];
        assert!(unknown.eq(expected), "{reasons:?}");
        let document: Value = serde_json::from_str(&report.json()).unwrap();
        let resources = &document["recording_resources"];
        assert_eq!(resources["peak_memory_bytes"], Value::Null);
        assert_eq!(resources["free_disk_bytes"], 6);
        assert_eq!(resources["acquisition_buffer_bytes_complete"], false);
        let text = report.text(false, plain());
        assert!(text.contains("  Peak recording RAM: unknown estimated / 5 B available\n"));
    }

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
            (json!({"maximum": 64}), "at most 64"),
            (json!({"minimum": 4}), "{\"minimum\":4}"),
            (json!(null), "nothing"),
        ] {
            assert_eq!(describe(&value), text);
        }
    }
}
