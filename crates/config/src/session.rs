use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt,
    num::NonZeroU64,
    ops::Deref,
    path::{Path, PathBuf},
    time::SystemTime,
};

use cam_recorder_model::{PixelFormat, RunId};
use sha2::{Digest, Sha256};

use crate::{
    MAX_DOCUMENT_BYTES,
    error::ConfigError,
    filename::StemValues,
    number::Number,
    parse,
    render::{self, Tables},
    settings::{CameraSettings, Settings},
    table::FloatLimits,
};

/// How far a frame rate can be off by the noise of a calculation, as a share of it.
const FRAME_RATE_NOISE: f64 = 1e-9;

/// A complete session file whose recording directory is still as written.
#[derive(Clone, Debug, PartialEq)]
pub struct DeclaredSession {
    settings: Settings,
    directory: String,
}

impl DeclaredSession {
    /// Reads and checks the content of a session file.
    ///
    /// The result depends on nothing but `content`: no camera, disk or
    /// environment is consulted. The first error found is returned.
    pub fn parse(content: &[u8]) -> Result<Self, ConfigError> {
        let (settings, directory) = parse::document(content)?;
        check_filename(&settings)?;
        Ok(Self {
            settings,
            directory,
        })
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// The recording directory as written. A relative one starts at the
    /// directory of the session file.
    pub fn directory(&self) -> &Path {
        Path::new(&self.directory)
    }

    /// Completes the session with the absolute path of its recording directory,
    /// which becomes part of the canonical JSON and its hash.
    ///
    /// One directory must not give several hashes, so a path with `.`, `..` or
    /// a superfluous slash is refused. Links are for the caller to resolve. The
    /// path has the form of Unix on every system.
    pub fn with_directory(self, directory: &Path) -> Result<RequestedSession, ConfigError> {
        Session::new(self.settings, directory).map(RequestedSession)
    }
}

/// What the operator asked for.
#[derive(Clone, Debug, PartialEq)]
pub struct RequestedSession(Session);

/// What the cameras and the frame trigger reported after they were set up.
///
/// Recordings are made and described with these values.
#[derive(Clone, Debug, PartialEq)]
pub struct AppliedSession(Session);

impl RequestedSession {
    /// Replaces the requested values by those read back from the hardware.
    ///
    /// The window keeps its frame counts, and the orientation stays because it
    /// only describes the mounting. Whether a value is close enough to the
    /// requested one is for the caller to judge.
    pub fn applied(&self, readback: &Readback) -> Result<AppliedSession, ReadbackError> {
        let mut settings = self.0.settings.clone();
        let expected: BTreeSet<&str> = settings
            .cameras
            .values()
            .map(|camera| camera.hardware_id.as_str())
            .collect();
        let reported: BTreeSet<&str> = readback.cameras.keys().map(String::as_str).collect();
        if expected != reported {
            return Err(ReadbackError::OtherCameras {
                expected: expected.into_iter().map(str::to_owned).collect(),
                reported: reported.into_iter().map(str::to_owned).collect(),
            });
        }

        settings.hardware.frame_rate_hz = parse::checked_frame_rate(
            "hardware.frame_rate_hz",
            &Number::from_float(readback.frame_rate_hz),
        )?;
        settings.hardware.pulse_width_us = parse::PULSE_WIDTH.check(
            "hardware.pulse_width_us",
            &Number::from_float(readback.pulse_width_us),
        )?;
        let mut formats = BTreeMap::new();
        for (name, camera) in &mut settings.cameras {
            let reported = &readback.cameras[&camera.hardware_id];
            let check = |key: &str, limits: FloatLimits, value| {
                limits.check(&format!("{name}.{key}"), &Number::from_float(value))
            };
            let CameraSettings {
                exposure_time_us,
                gain_db,
                black_level,
                gamma,
                ..
            } = reported.settings;
            check("exposure_time_us", parse::EXPOSURE, exposure_time_us)?;
            check("gain_db", parse::GAIN, gain_db)?;
            check("black_level", parse::BLACK_LEVEL, black_level)?;
            check("gamma", parse::GAMMA, gamma)?;
            camera.settings = reported.settings.clone();
            formats.insert(camera.hardware_id.clone(), reported.pixel_format);
        }
        settings.pixel_format = common_format(formats)?;
        Ok(AppliedSession(self.0.with_settings(settings)?.0))
    }
}

fn common_format(formats: BTreeMap<String, PixelFormat>) -> Result<PixelFormat, ReadbackError> {
    let mut distinct = formats.values();
    match distinct.next() {
        Some(first) if distinct.all(|format| format == first) => Ok(*first),
        _ => Err(ReadbackError::MixedPixelFormats(formats)),
    }
}

/// The values read back from the frame trigger and all cameras.
#[derive(Clone, Debug, PartialEq)]
pub struct Readback {
    pub frame_rate_hz: f64,
    pub pulse_width_us: f64,
    /// By hardware ID, so that no camera can be taken for another.
    pub cameras: BTreeMap<String, CameraReadback>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CameraReadback {
    pub pixel_format: PixelFormat,
    pub settings: CameraSettings,
}

/// Values read back from the hardware that cannot describe a recording.
#[derive(Clone, Debug, PartialEq)]
pub enum ReadbackError {
    /// The hardware IDs differ from those of the session.
    OtherCameras {
        expected: Vec<String>,
        reported: Vec<String>,
    },
    /// The pixel format by hardware ID.
    MixedPixelFormats(BTreeMap<String, PixelFormat>),
    /// A value that the session file could not hold either.
    Setting(ConfigError),
}

impl From<ConfigError> for ReadbackError {
    fn from(error: ConfigError) -> Self {
        Self::Setting(error)
    }
}

impl fmt::Display for ReadbackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OtherCameras { expected, reported } => write!(
                f,
                "settings were read back from cameras {}, but the session uses {}",
                reported.join(", "),
                expected.join(", ")
            ),
            Self::MixedPixelFormats(formats) => {
                let formats: Vec<String> = formats
                    .iter()
                    .map(|(camera, format)| format!("{camera} {format}"))
                    .collect();
                write!(
                    f,
                    "the cameras report different pixel formats: {}",
                    formats.join(", ")
                )
            }
            Self::Setting(error) => write!(f, "the hardware reports an unusable value: {error}"),
        }
    }
}

impl Error for ReadbackError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            // The message already contains the one of the error itself.
            Self::Setting(error) => error.source(),
            Self::OtherCameras { .. } | Self::MixedPixelFormats(_) => None,
        }
    }
}

/// The part that requested and applied sessions have in common.
///
/// It cannot be changed, so its JSON, hash and TOML always describe its
/// settings.
#[derive(Clone, Debug, PartialEq)]
pub struct Session {
    settings: Settings,
    directory: PathBuf,
    canonical_json: String,
    sha256: String,
    effective_toml: String,
}

impl Session {
    fn new(settings: Settings, directory: &Path) -> Result<Self, ConfigError> {
        let refuse = |problem| ConfigError::new("recording.directory", problem);
        let text = directory
            .to_str()
            .ok_or_else(|| refuse("must resolve to a UTF-8 path"))?;
        // It is a path of the computer that records, whatever system reads it.
        let inner = text
            .strip_prefix('/')
            .ok_or_else(|| refuse("must resolve to an absolute path"))?;
        let mut names = inner.split('/').filter(|_| !inner.is_empty());
        if names.any(|name| matches!(name, "" | "." | "..")) {
            return Err(refuse(
                "must resolve to a path without ., .. or extra slashes",
            ));
        }
        if text.contains('\0') {
            return Err(refuse("must not contain a NUL character"));
        }
        let canonical_json = render::canonical_json(&settings, text);
        let effective_toml = render::effective_toml(&settings, text);
        for (field, what, document) in [
            (
                "resolved_configuration",
                "the canonical JSON of the session",
                &canonical_json,
            ),
            (
                "effective_toml",
                "the effective TOML of the session",
                &effective_toml,
            ),
        ] {
            if document.len() > MAX_DOCUMENT_BYTES {
                return Err(parse::too_many_bytes(field, what, document.len()));
            }
        }
        let sha256 = Sha256::digest(canonical_json.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Ok(Self {
            settings,
            directory: directory.to_owned(),
            canonical_json,
            sha256,
            effective_toml,
        })
    }

    /// The same session with other settings.
    pub(crate) fn with_settings(
        &self,
        settings: Settings,
    ) -> Result<RequestedSession, ConfigError> {
        check_filename(&settings)?;
        Self::new(settings, &self.directory).map(RequestedSession)
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Whether a session file with these settings needs no change to give the `other`
    /// ones, and the other way round.
    ///
    /// This is equality, but for a frame rate that [`Self::has_frame_rate`].
    pub fn has_same_settings(&self, other: &Self) -> bool {
        if self.canonical_json == other.canonical_json {
            return true;
        }
        if !other.has_frame_rate(self.settings.hardware.frame_rate_hz) {
            return false;
        }
        let mut settings = self.settings.clone();
        settings.hardware.frame_rate_hz = other.settings.hardware.frame_rate_hz;
        render::canonical_json(&settings, &self.directory_text()) == other.canonical_json
    }

    /// Whether these settings are the same ones with the frame rate `rate`.
    ///
    /// It must differ only by the noise of a calculation: a board that was set to
    /// 59.94 Hz reports 59.939999999999976 Hz. And each timing limit must be met by both
    /// rates or by none, because only one of them could start a recording otherwise.
    ///
    /// This is the one rule for a change of the rate, for a session file as well as for
    /// a draft. It makes no difference which of the two rates these settings have.
    pub fn has_frame_rate(&self, rate: f64) -> bool {
        let own = self.settings.hardware.frame_rate_hz;
        if (own - rate).abs() > own.abs().max(rate.abs()) * FRAME_RATE_NOISE {
            return false;
        }
        let mut other = self.settings.clone();
        other.hardware.frame_rate_hz = rate;
        let limits = self.settings.timing_limits().into_iter();
        limits
            .zip(other.timing_limits())
            .all(|(now, then)| then.is_met() == now.is_met())
    }

    /// Every key of a session file with the value that it has here, all defaults
    /// included and repeated for each camera.
    pub fn tables(&self) -> Tables {
        render::tables(&self.settings, &self.directory_text())
    }

    /// The same values as in [`Self::tables`], but one that more than half of the
    /// cameras share is only in the table `camera`.
    pub fn compact_tables(&self) -> Tables {
        render::compact_tables(&self.settings, &self.directory_text())
    }

    fn directory_text(&self) -> Cow<'_, str> {
        // The path was checked to be UTF-8.
        self.directory.to_string_lossy()
    }

    /// The absolute recording directory. It need not exist.
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// All settings with their defaults, in one form for equal sessions.
    pub fn canonical_json(&self) -> &str {
        &self.canonical_json
    }

    /// The SHA-256 of [`Self::canonical_json`] in lowercase hexadecimal digits.
    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    /// A session file that reads back as this session.
    pub fn effective_toml(&self) -> &str {
        &self.effective_toml
    }

    /// The name of a recording without its extension.
    ///
    /// `recording` counts the accepted recordings of the run from 1. Different
    /// recordings can get equal names, which the caller has to tell apart.
    pub fn recording_stem(
        &self,
        at: SystemTime,
        recording: NonZeroU64,
        run: RunId,
    ) -> Result<String, ConfigError> {
        stem(&self.settings, at, recording, run)
    }
}

impl Deref for RequestedSession {
    type Target = Session;

    fn deref(&self) -> &Session {
        &self.0
    }
}

impl Deref for AppliedSession {
    type Target = Session;

    fn deref(&self) -> &Session {
        &self.0
    }
}

fn stem(
    settings: &Settings,
    at: SystemTime,
    recording: NonZeroU64,
    run: RunId,
) -> Result<String, ConfigError> {
    let common = |size: fn(&CameraSettings) -> u64| {
        let mut sizes = settings
            .cameras
            .values()
            .map(|camera| size(&camera.settings));
        let first = sizes.next()?;
        sizes.all(|size| size == first).then_some(first)
    };
    settings.recording.filename.stem(&StemValues {
        at,
        recording,
        run,
        frame_rate_hz: settings.hardware.frame_rate_hz,
        cameras: settings.cameras.len(),
        width: common(|settings| settings.readout_region.width()),
        height: common(|settings| settings.readout_region.height()),
        pixel_format: settings.pixel_format,
    })
}

/// Finds a template that some recording could not use before any is due.
///
/// Numbers from 1 to 10 stand for all others. The digits of a name matter only
/// where one digit alone completes a refused name, as in `com7` or `take.h5`.
/// Next to another digit it does not, so if 10 is accepted, every longer or
/// padded number is too. The other tags have the same value in the whole session
/// or always several characters, apart from `<unix>` in the first ten seconds of
/// 1970.
fn check_filename(settings: &Settings) -> Result<(), ConfigError> {
    let run = RunId::from_bytes([0; 16]);
    (1..=10)
        .filter_map(NonZeroU64::new)
        .try_for_each(|recording| stem(settings, SystemTime::UNIX_EPOCH, recording, run).map(drop))
}
