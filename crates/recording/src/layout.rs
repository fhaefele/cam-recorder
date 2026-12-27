//! The names in a recording, for its reader and its writer.
//!
//! A reader takes an optional part that is not there for one that was never
//! recorded. So it reports every name that is not listed here: it can be a
//! listed one that was damaged.

/// The largest image that is read. No recording can be stored with larger ones.
pub const MAX_IMAGE_BYTES: u64 = 32 << 20;
/// The same for one image of every camera together.
pub const MAX_GROUP_BYTES: u64 = 2 * MAX_IMAGE_BYTES;
/// Chunks of the images of all cameras together. 100,000 images of four cameras
/// with 2048 lines have 3.2 million. A list of them needs 64 MiB, whether they
/// were written or not.
pub const MAX_CHUNKS: u64 = 4 << 20;
/// The recorder counts them for the frame ID and the time of each stored image.
pub const EVIDENCE_BYTES_PER_IMAGE: u64 = 16;
/// The longest hardware identity of a camera, in characters.
pub const MAX_ID_CHARACTERS: usize = 512;

/// The type of a column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Column {
    U64,
    I64,
    F64,
    Boolean,
    Text,
    /// Codes of 32 bits for texts in another column, see [`DICTIONARY`].
    Dictionary,
    /// The texts of a dictionary. Everything else has a value per row.
    DictionaryTexts,
}

/// What follows the name of a column with codes in the name of its texts.
pub const DICTIONARY: &str = "_dictionary";

/// What a group of the file contains.
#[derive(Clone, Copy, Debug)]
pub struct Group {
    /// Attributes that every recording has.
    pub required: &'static [&'static str],
    /// Attributes that can be missing or that are checked in their own way.
    pub optional: &'static [&'static str],
    /// Numbers that follow from others and are therefore not stored.
    pub derived: &'static [&'static str],
    pub columns: &'static [(&'static str, Column)],
    /// Groups and the datasets that are not columns.
    pub members: &'static [&'static str],
}

impl Group {
    const EMPTY: Self = Self {
        required: &[],
        optional: &[],
        derived: &[],
        columns: &[],
        members: &[],
    };

    pub fn has_attribute(&self, name: &str) -> bool {
        [self.required, self.optional, self.derived]
            .iter()
            .any(|names| names.contains(&name))
    }

    pub fn has_member(&self, name: &str) -> bool {
        let is_column = |(column, kind): &(&str, Column)| match name.strip_prefix(column) {
            Some("") => true,
            Some(DICTIONARY) => *kind == Column::Dictionary,
            _ => false,
        };
        self.members.contains(&name) || self.columns.iter().any(is_column)
    }
}

/// Besides these members, there is a group for each camera, such as `Camera_3`.
pub const VIDEO: Group = Group {
    required: &["source", "cam_recorder_schema_version"],
    members: &["recording"],
    ..Group::EMPTY
};

pub const RECORDING: Group = Group {
    required: &[
        "completion_state",
        "valid",
        "capture_complete",
        "failure_cause",
        "trigger_timestamp_ns",
    ],
    derived: &["trigger_frame_index"],
    columns: &[("losses", Column::Text), ("evidence", Column::Text)],
    // The last one is added to a finished recording by a tool that compares the
    // cameras with each other.
    members: &[
        "configuration",
        "recording_trigger",
        "rejected_triggers",
        "validation",
    ],
    ..Group::EMPTY
};

pub const CONFIGURATION: Group = Group {
    required: &["fps", "pre_trigger_frames", "post_trigger_frames"],
    optional: &[
        "configuration_revision",
        "resolved_configuration_json",
        "configuration_sha256",
        "requested_configuration_json",
        "requested_configuration_sha256",
        "filename_template",
        "output_filename",
    ],
    members: &["effective-session.toml"],
    ..Group::EMPTY
};

pub const TRIGGER: Group = Group {
    required: &[
        "event_id",
        "request_source",
        "configured_input",
        "decision",
        "request_detected_ns",
        "decision_timestamp_ns",
        "boundary_committed_ns",
        "acknowledgement_route_startup_validated",
        "acknowledgement_route_startup_json",
        "acknowledgement_high_started_ns",
        "acknowledgement_high_completed_ns",
        "acknowledgement_low_started_ns",
        "acknowledgement_low_completed_ns",
        "acknowledgement_failure",
    ],
    columns: &[
        ("boundary_camera_id", Column::Text),
        ("boundary_frame_id", Column::U64),
    ],
    ..Group::EMPTY
};

pub const REJECTIONS: Group = Group {
    required: &["omitted_count", "limit"],
    columns: &[
        ("timestamp_ns", Column::I64),
        ("reason", Column::Text),
        ("source", Column::Text),
        ("decision_timestamp_ns", Column::I64),
        ("configured_input", Column::Dictionary),
        ("acknowledgement_route_startup_json", Column::Dictionary),
        ("acknowledgement_route_startup_validated", Column::Boolean),
    ],
    ..Group::EMPTY
};

pub const CAMERA: Group = Group {
    optional: &["id"],
    derived: &[
        "expected_observations",
        "pre_trigger_observations",
        "post_trigger_observations",
        "available_frames",
    ],
    columns: &[("frame_id", Column::U64), ("timestamp_ns", Column::I64)],
    members: &["images", "settings", "timing", "accounting", "observations"],
    ..Group::EMPTY
};

/// A separate column for observations can omit the source when it has
/// more rows than the images. The images always have it.
pub(crate) const FRAME_ID: Group = Group {
    optional: &["source"],
    ..Group::EMPTY
};

/// Whether these are the columns of the images and the observations of a camera.
/// The recorder stores them once if no frame was lost. Nothing else has two
/// names.
pub(crate) fn is_shared(one: &str, other: &str) -> bool {
    let is_column_of = |images: &str, observations: &str| {
        let Some((camera, name)) = images.rsplit_once('/') else {
            return false;
        };
        observations == format!("{camera}/observations/{name}")
            && CAMERA.columns.iter().any(|(column, _)| *column == name)
    };
    is_column_of(one, other) || is_column_of(other, one)
}

pub const SETTINGS: Group = Group {
    required: &[
        "roi",
        "image_shape",
        "pixel_format",
        "bit_depth",
        "exposure_time_us",
        "gain_db",
        "black_level",
        "gamma",
        "reverse_horizontal",
        "reverse_vertical",
    ],
    ..Group::EMPTY
};

pub const TIMING: Group = Group {
    required: &[
        "configured_rate_hz",
        "observed_frames",
        "frame_id_gaps",
        "clock_source",
        "nonmonotonic_timestamps",
        "stall_count",
        "longest_interval_ns",
        "drift_ns",
        "interval_stddev_ns",
        "drift_ppm",
        "sustained_drift",
    ],
    optional: &["observed_rate_hz", "receive_rate_hz", "segment_rate_hz"],
    ..Group::EMPTY
};

/// Has the counters that the camera and its transport offer.
pub const ACCOUNTING: Group = Group {
    optional: &[
        "source",
        "expected_input_pulses",
        "generated_camera_triggers",
        "accepted_frames",
        "transport_events",
        "framegrabber_buffer_count",
        "framegrabber_overflow_count",
        "camera_dropped_frame_count",
        "camera_frame_corrupt_count",
        "incomplete_frame_count",
        "trigger_acknowledgement_failures",
        "period_limit_violations",
        "trigger_count_tolerance",
    ],
    columns: &[("acquisition_latency_ns", Column::I64)],
    ..Group::EMPTY
};

pub const OBSERVATIONS: Group = Group {
    columns: &[
        ("status", Column::Dictionary),
        ("source", Column::Dictionary),
        ("clock_source", Column::Dictionary),
        ("device_clock_source", Column::Dictionary),
        ("device_clock_reason", Column::Dictionary),
        ("frame_id", Column::U64),
        ("frame_id_available", Column::Boolean),
        ("timestamp_ns", Column::I64),
        ("device_timestamp_ns", Column::U64),
        ("device_timestamp_available", Column::Boolean),
        ("raw_ticks", Column::U64),
        ("raw_ticks_available", Column::Boolean),
        ("tick_frequency_hz", Column::F64),
        ("received_timestamp_ns", Column::I64),
    ],
    ..Group::EMPTY
};
