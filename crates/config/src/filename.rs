//! Names of recordings, built from a template such as
//! `cam-<timestamp>-<recording:06>`.

use std::{num::NonZeroU64, time::SystemTime};

use cam_recorder_model::{PixelFormat, RunId, UtcTime};

use crate::{
    error::{Bounds, ConfigError},
    float_text,
    number::Actual,
};

const FIELD: &str = "recording.filename";
const MAX_TEMPLATE_BYTES: usize = 256;
const MAX_PADDING: usize = 32;

/// A template for the file name of a recording without its extension.
///
/// Names stay inside the run directory and work on Linux, macOS and Windows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilenameTemplate {
    source: String,
    parts: Vec<Part>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Part {
    Literal(String),
    /// Padded with zeros to this many digits.
    Tag(Tag, usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tag {
    Timestamp,
    Date,
    Time,
    CompactTimestamp,
    Year,
    Month,
    Day,
    Unix,
    Recording,
    Run,
    Fps,
    Cameras,
    Width,
    Height,
    PixelFormat,
}

impl Tag {
    const ALL: [Self; 15] = [
        Self::Timestamp,
        Self::Date,
        Self::Time,
        Self::CompactTimestamp,
        Self::Year,
        Self::Month,
        Self::Day,
        Self::Unix,
        Self::Recording,
        Self::Run,
        Self::Fps,
        Self::Cameras,
        Self::Width,
        Self::Height,
        Self::PixelFormat,
    ];

    /// The name and the most bytes the value may take.
    const fn name_and_size(self) -> (&'static str, usize) {
        match self {
            Self::Timestamp => ("timestamp", 26),
            Self::Date => ("date", 10),
            Self::Time => ("time", 15),
            Self::CompactTimestamp => ("compact_timestamp", 20),
            Self::Year => ("year", 4),
            Self::Month => ("month", 2),
            Self::Day => ("day", 2),
            Self::Unix => ("unix", 20),
            Self::Recording => ("recording", 20),
            Self::Run => ("run", 32),
            Self::Fps => ("fps", 24),
            Self::Cameras => ("cameras", 1),
            Self::Width => ("width", 20),
            Self::Height => ("height", 20),
            Self::PixelFormat => ("pixel_format", 6),
        }
    }

    fn find(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|tag| tag.name_and_size().0 == name)
    }
}

/// What the tags of a template stand for in one recording.
pub(crate) struct StemValues {
    pub(crate) at: SystemTime,
    pub(crate) recording: NonZeroU64,
    pub(crate) run: RunId,
    pub(crate) frame_rate_hz: f64,
    pub(crate) cameras: usize,
    /// `None` if the cameras differ.
    pub(crate) width: Option<u64>,
    pub(crate) height: Option<u64>,
    pub(crate) pixel_format: PixelFormat,
}

impl FilenameTemplate {
    pub(crate) const DEFAULT: &str = "cam-<timestamp>-<recording:06>";

    /// The longest name a template may produce. It leaves room within the 255
    /// bytes of a directory entry for a `-999` that tells equal names apart and
    /// the longest extension, `.incomplete.h5`.
    pub const MAX_STEM_BYTES: usize = 255 - "-999".len() - ".incomplete.h5".len();

    /// As written in the session file.
    pub fn as_str(&self) -> &str {
        &self.source
    }

    pub(crate) fn parse(source: &str) -> Result<Self, ConfigError> {
        if source.is_empty() || source.len() > MAX_TEMPLATE_BYTES {
            return Err(size_error(
                FIELD,
                format!("{FIELD} must have 1 to {MAX_TEMPLATE_BYTES} UTF-8 bytes"),
                source.len(),
                Some(1),
                MAX_TEMPLATE_BYTES,
            ));
        }
        let mut parts = Vec::new();
        let mut rest = source;
        while !rest.is_empty() {
            if let Some(tagged) = rest.strip_prefix('<') {
                let (tag, after) = tagged.split_once('>').ok_or_else(malformed_tag)?;
                parts.push(parse_tag(tag)?);
                rest = after;
            } else {
                let (literal, after) = rest.split_at(rest.find('<').unwrap_or(rest.len()));
                if literal.chars().any(is_unsafe) {
                    return Err(ConfigError::new(
                        FIELD,
                        "must not contain a path separator, a control character \
                         or any of < > : \" | ? * outside of tags",
                    ));
                }
                parts.push(Part::Literal(literal.to_owned()));
                rest = after;
            }
        }
        let largest = parts
            .iter()
            .map(|part| match part {
                Part::Literal(text) => text.len(),
                Part::Tag(tag, padding) => tag.name_and_size().1.max(*padding),
            })
            .sum();
        if largest > Self::MAX_STEM_BYTES {
            let limit = Self::MAX_STEM_BYTES;
            return Err(size_error(
                "recording.filename.maximum_stem",
                format!("{FIELD} may produce names of more than {limit} bytes"),
                largest,
                None,
                limit,
            ));
        }
        Ok(Self {
            source: source.to_owned(),
            parts,
        })
    }

    pub(crate) fn stem(&self, values: &StemValues) -> Result<String, ConfigError> {
        let mut stem = String::new();
        for part in &self.parts {
            match part {
                Part::Literal(text) => stem += text,
                Part::Tag(tag, padding) => {
                    let (name, size) = tag.name_and_size();
                    let value = values.get(*tag).ok_or_else(|| {
                        ConfigError::new(
                            FIELD,
                            format_args!("tag <{name}> is ambiguous, the cameras differ"),
                        )
                    })?;
                    if value.len() > size {
                        return Err(ConfigError::new(
                            FIELD,
                            format_args!("tag <{name}> has a value of more than {size} bytes"),
                        ));
                    }
                    stem += &format!("{value:0>padding$}");
                }
            }
        }
        if is_portable(&stem) {
            Ok(stem)
        } else {
            Err(ConfigError::new(
                FIELD,
                format_args!(
                    "produces the name {stem:?}. A name must not end in a dot, a space or .h5, \
                     contain .incomplete or be a reserved device name such as CON"
                ),
            ))
        }
    }
}

impl StemValues {
    /// The text for `tag`, or `None` if the cameras do not agree on it.
    fn get(&self, tag: Tag) -> Option<String> {
        let at = UtcTime::from(self.at);
        let date = format!("{:04}-{:02}-{:02}", at.year, at.month, at.day);
        let time = format!(
            "{:02}-{:02}-{:02}-{:06}",
            at.hour, at.minute, at.second, at.microsecond
        );
        Some(match tag {
            Tag::Timestamp => format!("{date}_{time}"),
            Tag::Date => date,
            Tag::Time => time,
            Tag::CompactTimestamp => (date + &time).replace('-', ""),
            Tag::Year => format!("{:04}", at.year),
            Tag::Month => format!("{:02}", at.month),
            Tag::Day => format!("{:02}", at.day),
            Tag::Unix => at.unix_seconds.to_string(),
            Tag::Recording => self.recording.to_string(),
            Tag::Run => self.run.to_string(),
            Tag::Fps => float_text::fifteen_digits(self.frame_rate_hz),
            Tag::Cameras => self.cameras.to_string(),
            Tag::Width => self.width?.to_string(),
            Tag::Height => self.height?.to_string(),
            Tag::PixelFormat => self.pixel_format.to_string(),
        })
    }
}

fn parse_tag(text: &str) -> Result<Part, ConfigError> {
    let (name, padding) = match text.split_once(':') {
        None => (text, None),
        Some((name, padding)) => (name, Some(padding)),
    };
    let tag = Tag::find(name).ok_or_else(malformed_tag)?;
    let Some(padding) = padding else {
        return Ok(Part::Tag(tag, 0));
    };
    if !matches!(padding.len(), 1 | 2) || !padding.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(malformed_tag());
    }
    let padding = padding.parse().map_err(|_| malformed_tag())?;
    if tag == Tag::Recording && (1..=MAX_PADDING).contains(&padding) {
        return Ok(Part::Tag(tag, padding));
    }
    let bounds = if tag == Tag::Recording {
        Bounds {
            minimum: Some(1),
            maximum: Some(MAX_PADDING as i64),
            ..Bounds::default()
        }
    } else {
        Bounds::default()
    };
    Err(ConfigError::with_message(
        format!("{FIELD}.{name}.padding"),
        format!("{FIELD} accepts a padding of 1 to {MAX_PADDING} digits, only for <recording>"),
    )
    .measured(Actual::Integer(padding.to_string()), "digits", bounds))
}

fn malformed_tag() -> ConfigError {
    ConfigError::new(FIELD, "contains an unknown or malformed tag")
}

fn size_error(
    field: &str,
    message: String,
    size: usize,
    minimum: Option<i64>,
    maximum: usize,
) -> ConfigError {
    let bounds = Bounds {
        minimum,
        maximum: Some(maximum as i64),
        ..Bounds::default()
    };
    ConfigError::with_message(field, message).measured(
        Actual::Integer(size.to_string()),
        "bytes",
        bounds,
    )
}

fn is_unsafe(character: char) -> bool {
    character.is_control() || r#"<>:"/\|?*"#.contains(character)
}

/// Whether every supported system accepts the name and no part of the recorder
/// can mistake the file for an incomplete one.
fn is_portable(stem: &str) -> bool {
    let lowercase = stem.to_lowercase();
    !stem.is_empty()
        && stem.len() <= FilenameTemplate::MAX_STEM_BYTES
        && !stem.ends_with(['.', ' '])
        && !stem.chars().any(is_unsafe)
        && !lowercase.contains(".incomplete")
        && !lowercase.ends_with(".h5")
        && !is_device_name(&lowercase)
}

/// Windows opens a device instead of a file for these names, whatever follows
/// the first dot.
fn is_device_name(lowercase: &str) -> bool {
    let name = lowercase
        .split_once('.')
        .map_or(lowercase, |(name, _)| name)
        .trim_end_matches(' ');
    if matches!(name, "con" | "prn" | "aux" | "nul") {
        return true;
    }
    let number = name
        .strip_prefix("com")
        .or_else(|| name.strip_prefix("lpt"));
    let mut number = number.unwrap_or_default().chars();
    matches!(number.next(), Some('1'..='9' | '¹' | '²' | '³')) && number.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::time::Duration;

    fn values() -> StemValues {
        StemValues {
            // 2031-02-03 04:05:06.000789 UTC
            at: SystemTime::UNIX_EPOCH + Duration::new(1_927_857_906, 789_000),
            recording: NonZeroU64::new(12_345).unwrap(),
            run: RunId::from_bytes([0xab; 16]),
            frame_rate_hz: 59.94,
            cameras: 3,
            width: Some(1024),
            height: Some(768),
            pixel_format: PixelFormat::Mono12,
        }
    }

    fn stem(template: &str) -> Result<String, ConfigError> {
        FilenameTemplate::parse(template)?.stem(&values())
    }

    #[test]
    fn tags_are_replaced_by_utc_times_and_session_values() {
        for (template, expected) in [
            ("a-<timestamp>", "a-2031-02-03_04-05-06-000789"),
            ("<date>T<time>", "2031-02-03T04-05-06-000789"),
            ("<compact_timestamp>", "20310203040506000789"),
            ("<year>.<month>.<day>.<unix>", "2031.02.03.1927857906"),
            ("<recording:03>_<recording:8>", "12345_00012345"),
            ("<run>", "abababababababababababababababab"),
            (
                "<fps>fps <cameras>x<width>x<height> <pixel_format>",
                "59.94fps 3x1024x768 Mono12",
            ),
            (".hidden é", ".hidden é"),
        ] {
            assert_eq!(stem(template).as_deref(), Ok(expected));
        }
    }

    #[test]
    fn unsafe_names_are_refused() {
        for template in [
            "a/b",
            "../x",
            r"a\b",
            "a:b",
            "a>",
            "a\n",
            "a\u{85}", // unsafe characters
            "<date",
            "<>",
            "<Date>",
            "<other>",
            "<recording:x>",
            "<recording:0004>",
            "<recording:>", // malformed tags
            "a.",
            "a ",
            "a.h5",
            "A.H5",
            "a.incomplete",
            "a.Incomplete.b", // file states
            "CON",
            "aux.txt",
            "nul .x",
            "com¹",
            "LPT9",
            "com<cameras>", // devices
        ] {
            let error = stem(template).expect_err(template);
            assert_eq!(error.field(), "recording.filename", "{template:?}");
            assert!(error.to_string().starts_with("recording.filename "));
        }
        for template in ["console", "com10", "com0", "lpt"] {
            assert_eq!(stem(template).as_deref(), Ok(template));
        }
    }

    #[test]
    fn sizes_are_limited_before_any_recording_exists() {
        let fits = format!("{}<recording:32>", "é".repeat(102));
        assert_eq!(stem(&fits).map(|stem| stem.len()), Ok(236));
        let long = stem(&format!("{fits}ab")).unwrap_err();
        assert_eq!(
            long.diagnostic_json().as_deref(),
            Some(
                r#"{"field":"recording.filename.maximum_stem","actual":238,"unit":"bytes","maximum":237}"#
            )
        );
        let template = stem(&"é".repeat(129)).unwrap_err();
        assert_eq!(
            template.diagnostic_json().as_deref(),
            Some(
                r#"{"field":"recording.filename","actual":258,"unit":"bytes","minimum":1,"maximum":256}"#
            )
        );
    }

    #[test]
    fn padding_belongs_to_the_recording_number() {
        assert_eq!(
            stem("<recording:33>")
                .unwrap_err()
                .diagnostic_json()
                .as_deref(),
            Some(
                r#"{"field":"recording.filename.recording.padding","actual":33,"unit":"digits","minimum":1,"maximum":32}"#
            )
        );
        assert_eq!(
            stem("<fps:04>").unwrap_err().diagnostic_json().as_deref(),
            Some(r#"{"field":"recording.filename.fps.padding","actual":4,"unit":"digits"}"#)
        );
    }

    proptest! {
        /// Whatever a template contains, its names are single, bounded and
        /// distinguishable from other files of the recorder.
        #[test]
        fn accepted_names_stay_in_the_run_directory(
            template in r#"([a-zA-Z.</>:\\ \-é]|\.\.|<recording>|<date>|<run>|\.incomplete|\.h5){1,12}"#
        ) {
            if let Ok(stem) = stem(&template) {
                let path = std::path::Path::new(&stem);
                prop_assert_eq!(path.file_name(), Some(path.as_os_str()));
                prop_assert!(stem.len() <= FilenameTemplate::MAX_STEM_BYTES);
                prop_assert!(!stem.contains(['/', '\\', ':']));
                prop_assert!(!stem.ends_with(".h5") && !stem.contains(".incomplete"));
            }
        }
    }
}
