//! The JSON report. Its keys are read by scripts, so they only change together
//! with `report_format_version`.

use super::Report;
use crate::{
    Attributes, Camera, Compression, Contents, Counts, Object, Observations, Rejections,
    StoredImages, StoredJson, Value,
    budget::{MAX_METADATA_BYTES, RefusedValue},
};
use serde::{Serialize, Serializer, ser::SerializeMap};
use serde_json::ser::Formatter;
use std::io;

pub(super) fn of_file(report: &Report, command: &impl Serialize) -> String {
    document(&Document::new(report, command))
}

/// A report as JSON that a person can read too.
///
/// Everything beyond printable ASCII is escaped, which JSON allows inside
/// strings. The report is then readable with every encoding and harmless in a
/// terminal. All keys must be text.
pub fn document(report: &impl Serialize) -> String {
    let mut json = Vec::new();
    let mut serializer = serde_json::Serializer::with_formatter(&mut json, Layout::default());
    // Only maps with keys that are no text can fail.
    report
        .serialize(&mut serializer)
        .expect("all keys are text");
    json.push(b'\n');
    String::from_utf8(json).expect("the layout only writes ASCII")
}

/// Everything that a recorder writes has a line of its own. Deeper values share
/// one, because their indentation can be much longer than they are.
const DEEPEST_LINES: usize = 8;

/// Pretty JSON that only grows by a fixed factor.
#[derive(Default)]
struct Layout {
    depth: usize,
    is_filled: bool,
}

impl Layout {
    fn line<W: ?Sized + io::Write>(&self, writer: &mut W) -> io::Result<()> {
        if self.depth > DEEPEST_LINES {
            return Ok(());
        }
        let indentation = [b' '; 2 * DEEPEST_LINES];
        writer.write_all(b"\n")?;
        writer.write_all(&indentation[..2 * self.depth])
    }

    fn open<W: ?Sized + io::Write>(&mut self, writer: &mut W, bracket: &[u8]) -> io::Result<()> {
        self.depth += 1;
        self.is_filled = false;
        writer.write_all(bracket)
    }

    fn close<W: ?Sized + io::Write>(&mut self, writer: &mut W, bracket: &[u8]) -> io::Result<()> {
        let is_deep = self.depth > DEEPEST_LINES;
        self.depth -= 1;
        if self.is_filled && !is_deep {
            self.line(writer)?;
        }
        self.is_filled = true;
        writer.write_all(bracket)
    }

    fn next<W: ?Sized + io::Write>(&mut self, writer: &mut W, is_first: bool) -> io::Result<()> {
        self.is_filled = true;
        if !is_first {
            writer.write_all(b",")?;
        }
        self.line(writer)
    }
}

impl Formatter for Layout {
    fn begin_array<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.open(writer, b"[")
    }

    fn end_array<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.close(writer, b"]")
    }

    fn begin_array_value<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        self.next(writer, first)
    }

    fn begin_object<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.open(writer, b"{")
    }

    fn end_object<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.close(writer, b"}")
    }

    fn begin_object_key<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        self.next(writer, first)
    }

    fn begin_object_value<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        writer.write_all(b": ")
    }

    fn write_string_fragment<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        fragment: &str,
    ) -> io::Result<()> {
        for character in fragment.chars() {
            if matches!(character, ' '..='~') {
                writer.write_all(&[character as u8])?;
                continue;
            }
            for unit in character.encode_utf16(&mut [0; 2]) {
                write!(writer, "\\u{unit:04x}")?;
            }
        }
        Ok(())
    }
}

#[derive(Serialize)]
struct Document<'a, C> {
    report_format_version: u32,
    kind: &'static str,
    path: String,
    size_bytes: Option<u64>,
    /// Whether the recorder gave the file its final name.
    published: Option<bool>,
    recording: Recording<'a>,
    configuration: Configuration<'a>,
    cameras: Vec<CameraReport<'a>>,
    camera_list_complete: bool,
    trigger: Option<Trigger<'a>>,
    rejected_triggers: Rejected<'a>,
    losses: Option<&'a [String]>,
    evidence: Evidence<'a>,
    errors: Vec<String>,
    warnings: Vec<String>,
    metadata_only: bool,
    metadata_budget_exhausted: bool,
    metadata_budget_bytes: u64,
    layout: &'a Attributes,
    #[serde(skip_serializing_if = "is_zero")]
    errors_omitted: u64,
    #[serde(skip_serializing_if = "is_zero")]
    warnings_omitted: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    first_metadata_refusal: Option<RefusedValue>,
    metadata_bytes_read: u64,
    #[serde(flatten)]
    command: &'a C,
}

fn is_zero(count: &u64) -> bool {
    *count == 0
}

impl<'a, C> Document<'a, C> {
    fn new(report: &'a Report, command: &'a C) -> Self {
        static NOTHING: std::sync::LazyLock<Contents> = std::sync::LazyLock::new(Contents::default);
        let recording = report.opened.as_ref().ok();
        let contents = recording.map_or(&*NOTHING, |recording| recording.contents());
        let metadata = recording
            .map(|recording| recording.metadata_use())
            .unwrap_or_default();
        let findings = recording.map(|recording| recording.findings());
        Self {
            report_format_version: 1,
            kind: "artifact",
            path: report.path.display().to_string(),
            size_bytes: match &report.opened {
                Ok(recording) => Some(recording.file_bytes()),
                Err(error) => error.file_bytes,
            },
            published: recording.map(|recording| recording.is_published()),
            recording: Recording {
                attributes: Stored {
                    attributes: &contents.recording,
                    own: &["trigger_frame_index"],
                },
                trigger_frame_index: contents.configuration.attributes.get("pre_trigger_frames"),
            },
            configuration: Configuration {
                attributes: Stored {
                    attributes: &contents.configuration.attributes,
                    own: &[
                        "applied_configuration",
                        "requested_configuration",
                        "effective_toml_available",
                    ],
                },
                applied_configuration: &contents.configuration.applied,
                requested_configuration: &contents.configuration.requested,
                effective_toml_available: contents.configuration.has_effective_toml,
            },
            cameras: contents
                .cameras
                .iter()
                .map(|camera| CameraReport::new(camera, contents))
                .collect(),
            camera_list_complete: contents.camera_list_complete,
            trigger: contents.trigger.as_ref().map(|trigger| Trigger {
                attributes: Stored {
                    attributes: &trigger.attributes,
                    own: &["boundary_camera_id", "boundary_frame_id"],
                },
                boundary_camera_id: trigger.boundary_cameras.as_deref(),
                boundary_frame_id: trigger.boundary_frame_ids.as_deref(),
            }),
            rejected_triggers: Rejected::new(&contents.rejections),
            losses: contents.losses.as_deref(),
            evidence: Evidence::new(contents),
            errors: report.errors(),
            warnings: report.warnings(),
            metadata_only: true,
            metadata_budget_exhausted: metadata.exhausted,
            metadata_budget_bytes: MAX_METADATA_BYTES,
            layout: &contents.layout,
            errors_omitted: findings.map_or(0, |findings| findings.omitted_errors()),
            warnings_omitted: findings.map_or(0, |findings| findings.omitted_notes()),
            first_metadata_refusal: metadata.first_refusal,
            metadata_bytes_read: metadata.bytes_read,
            command,
        }
    }
}

/// Attributes as they are in the file, beside other fields of the same object. No
/// recorder stores one with the name of such a field, and an object that has a
/// name twice means different things to different programs.
struct Stored<'a> {
    attributes: &'a Attributes,
    /// The names of the other fields.
    own: &'static [&'static str],
}

impl Serialize for Stored<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let attributes = self.attributes.iter();
        serializer.collect_map(attributes.filter(|(name, _)| !self.own.contains(name)))
    }
}

#[derive(Serialize)]
struct Recording<'a> {
    #[serde(flatten)]
    attributes: Stored<'a>,
    trigger_frame_index: Option<&'a Value>,
}

#[derive(Serialize)]
struct Configuration<'a> {
    #[serde(flatten)]
    attributes: Stored<'a>,
    #[serde(skip_serializing_if = "StoredJson::is_missing")]
    applied_configuration: &'a StoredJson,
    #[serde(skip_serializing_if = "StoredJson::is_missing")]
    requested_configuration: &'a StoredJson,
    #[serde(skip_serializing_if = "Option::is_none")]
    effective_toml_available: Option<bool>,
}

#[derive(Serialize)]
struct Trigger<'a> {
    #[serde(flatten)]
    attributes: Stored<'a>,
    boundary_camera_id: Option<&'a [String]>,
    boundary_frame_id: Option<&'a [u64]>,
}

#[derive(Serialize)]
struct Rejected<'a> {
    count: Option<u64>,
    by_reason: Option<&'a Counts>,
    by_source: Option<&'a Counts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    omitted_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    limit: Option<&'a str>,
}

impl<'a> Rejected<'a> {
    fn new(rejections: &'a Rejections) -> Self {
        let omitted = rejections.omitted.as_ref();
        Self {
            count: rejections.count,
            by_reason: rejections.by_reason.as_ref(),
            by_source: rejections.by_source.as_ref(),
            omitted_count: omitted.map(|omitted| omitted.count),
            limit: omitted.map(|omitted| omitted.limit.as_str()),
        }
    }
}

#[derive(Serialize)]
struct Evidence<'a> {
    count: Option<u64>,
    by_kind: Option<Counts>,
    by_camera: Option<Counts>,
    entries: Option<&'a [Object]>,
}

impl<'a> Evidence<'a> {
    fn new(contents: &'a Contents) -> Self {
        let entries = contents.evidence.as_deref();
        Self {
            count: contents.evidence_count(),
            by_kind: entries.map(|entries| super::count_values(entries, "kind")),
            by_camera: entries.map(|entries| super::count_values(entries, "camera_id")),
            entries,
        }
    }
}

/// The fields of a [`CameraReport`].
const CAMERA_NAMES: &[&str] = &[
    "group",
    "name",
    "hardware_id",
    "frame_count",
    "image_shape",
    "dtype",
    "orientation",
    "image_bytes",
    "storage",
    "frame_id_source",
    "settings",
    "timing",
    "accounting",
    "observations",
    "expected_observations",
    "pre_trigger_observations",
    "post_trigger_observations",
    "available_frames",
];

#[derive(Serialize)]
struct CameraReport<'a> {
    #[serde(flatten)]
    attributes: Stored<'a>,
    group: &'a str,
    name: &'a str,
    hardware_id: Option<&'a str>,
    frame_count: Option<u64>,
    image_shape: Option<[u64; 2]>,
    dtype: Option<&'a str>,
    orientation: Option<&'a serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    image_bytes: Option<u128>,
    #[serde(skip_serializing_if = "Option::is_none")]
    storage: Option<Storage<'a>>,
    frame_id_source: Option<&'a str>,
    settings: Option<&'a Attributes>,
    timing: Option<&'a Attributes>,
    accounting: Option<&'a Attributes>,
    observations: ObservationReport<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expected_observations: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pre_trigger_observations: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    post_trigger_observations: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    available_frames: Option<u64>,
}

impl<'a> CameraReport<'a> {
    fn new(camera: &'a Camera, contents: &Contents) -> Self {
        let images = camera.stored_images.as_ref();
        let derived = camera.derived_counts(&contents.configuration);
        Self {
            attributes: Stored {
                attributes: &camera.attributes,
                own: CAMERA_NAMES,
            },
            group: &camera.group,
            name: &camera.name,
            hardware_id: camera.hardware_id.as_deref(),
            frame_count: images.map(|images| images.count),
            image_shape: images.map(|images| [images.height, images.width]),
            dtype: images.map(|images| images.sample_type.as_str()),
            orientation: camera.stored_orientation.as_ref(),
            image_bytes: images.and_then(|images| images.bytes),
            storage: images.map(Storage::new),
            frame_id_source: camera.frame_id_source.as_deref(),
            settings: camera.settings.as_ref(),
            timing: camera.timing.as_ref(),
            accounting: camera.accounting.as_ref(),
            observations: ObservationReport::new(&camera.observations),
            expected_observations: derived.map(|counts| counts.expected_observations),
            pre_trigger_observations: derived.map(|counts| counts.pre_trigger_observations),
            post_trigger_observations: derived.map(|counts| counts.post_trigger_observations),
            available_frames: derived.map(|counts| counts.available_frames),
        }
    }
}

#[derive(Serialize)]
struct Storage<'a> {
    chunks: Option<&'a [u64]>,
    compression: Option<&'static str>,
    compression_opts: Option<u32>,
    shuffle: bool,
    fletcher32: bool,
}

impl<'a> Storage<'a> {
    fn new(images: &'a StoredImages) -> Self {
        let (compression, compression_opts) = match images.compression {
            None => (None, None),
            Some(Compression::Gzip { level }) => (Some("gzip"), level),
            Some(Compression::Lzf) => (Some("lzf"), None),
            Some(Compression::Unknown) => (Some("unknown"), None),
        };
        Self {
            chunks: images.chunks.as_deref(),
            compression,
            compression_opts,
            shuffle: images.shuffled,
            fletcher32: images.checksums,
        }
    }
}

#[derive(Serialize)]
struct ObservationReport<'a> {
    count: Option<u64>,
    by_status: Option<&'a Counts>,
    clock_sources: Option<&'a Counts>,
    device_clock_sources: Option<&'a Counts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    device_timestamp_available_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    raw_ticks_available_count: Option<u64>,
}

impl<'a> ObservationReport<'a> {
    fn new(observations: &'a Observations) -> Self {
        Self {
            count: observations.count,
            by_status: observations.by_status.as_ref(),
            clock_sources: observations.clock_sources.as_ref(),
            device_clock_sources: observations.device_clock_sources.as_ref(),
            device_timestamp_available_count: observations.with_device_timestamp,
            raw_ticks_available_count: observations.with_raw_ticks,
        }
    }
}

impl StoredJson {
    fn is_missing(&self) -> bool {
        *self == Self::Missing
    }
}

impl Serialize for StoredJson {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.object().serialize(serializer)
    }
}

impl Serialize for Attributes {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.iter())
    }
}

/// JSON has no way to write a number that is not finite, so it becomes `null`.
impl Serialize for Value {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Boolean(value) => serializer.serialize_bool(*value),
            Self::Integer(value) => serializer.serialize_i128(*value),
            Self::Float(value) => serializer.serialize_f64(*value),
            Self::Text(value) => serializer.serialize_str(value),
            Self::List(values) => values.serialize(serializer),
        }
    }
}

impl Serialize for RefusedValue {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(2))?;
        map.serialize_entry("requested_bytes", &self.requested_bytes)?;
        map.serialize_entry("available_bytes", &self.available_bytes)?;
        map.end()
    }
}
