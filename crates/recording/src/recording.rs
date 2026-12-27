use crate::{
    budget::MetadataUse,
    container::{Container, Element, Unreadable},
    contents::{CompletionState, Contents},
    file::PinnedFile,
    findings::{Findings, Impact},
    images::{FrameError, Samples},
    load::load,
    loader::{self, Loader},
    observed::{self, ObservedFrame},
    timeline::Timeline,
    value::Value,
};
use std::{fmt, fs::Metadata, io, path::Path, sync::Arc, thread};
use toml::de::{DeTable, DeValue};

/// The layout version that this program reads and writes.
pub const SCHEMA_VERSION: i128 = 4;
const SOURCE: &str = "cam-recorder";
const EFFECTIVE_TOML: &str = "/Video/recording/configuration/effective-session.toml";
/// The library follows nested types by recursion. The main thread of Windows is
/// too small for the deepest nesting that it accepts.
const LOADING_STACK_BYTES: usize = 16 << 20;

/// An open recording file, however damaged or contradictory its contents are.
///
/// It stays the file that was opened even if another one takes its name.
pub struct Recording {
    file: Arc<PinnedFile>,
    container: Container,
    contents: Contents,
    findings: Findings,
    metadata: MetadataUse,
    is_published: bool,
    playback: Playback,
}

/// Whether the images can be shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Playback {
    /// All images have a known position.
    Ready(Timeline),
    /// The recorder did not publish the file, or not yet.
    Unpublished(&'static str),
    /// Which image is which is uncertain.
    Refused(String),
    /// The images are sound but their positions are unknown.
    PositionsUnknown(String),
}

/// Why a file cannot be read as a recording at all.
#[derive(Debug)]
pub struct OpenError {
    /// The size of the file, if it could be opened.
    pub file_bytes: Option<u64>,
    pub problem: OpenProblem,
}

#[derive(Debug)]
pub enum OpenProblem {
    File(io::Error),
    /// Not HDF5, damaged, or with objects that no recording has.
    Unreadable(String),
    UnsupportedLayout(FoundLayout),
}

/// The layout of a file that this program does not read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FoundLayout {
    /// From a recorder before the layout had a version.
    BeforeVersions,
    /// What the file says about its writer and version, in words.
    Marked { source: String, version: String },
    /// HDF5, but not from a camera recorder.
    Foreign,
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.problem {
            OpenProblem::File(error) => error.fmt(f),
            OpenProblem::Unreadable(problem) => f.write_str(problem),
            OpenProblem::UnsupportedLayout(found) => write!(
                f,
                "unsupported recording layout: expected cam-recorder Video schema \
                 {SCHEMA_VERSION} ({found})"
            ),
        }
    }
}

impl std::error::Error for OpenError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.problem {
            OpenProblem::File(error) => error.source(),
            _ => None,
        }
    }
}

impl fmt::Display for FoundLayout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BeforeVersions => f.write_str("found the older layout without a version"),
            Self::Marked { source, version } => {
                write!(f, "found source {source}, version {version}")
            }
            Self::Foreign => f.write_str("found no Video group"),
        }
    }
}

impl From<Unreadable> for OpenProblem {
    fn from(error: Unreadable) -> Self {
        Self::Unreadable(error.0)
    }
}

struct Loaded {
    container: Container,
    contents: Contents,
    findings: Findings,
    metadata: MetadataUse,
}

impl Recording {
    /// Reads and checks everything but the images.
    pub fn open(path: &Path) -> Result<Self, OpenError> {
        let file = PinnedFile::open(path).map_err(|error| OpenError {
            file_bytes: None,
            problem: OpenProblem::File(error),
        })?;
        Self::of_file(path, Arc::new(file))
    }

    fn of_file(path: &Path, file: Arc<PinnedFile>) -> Result<Self, OpenError> {
        let Loaded {
            container,
            contents,
            mut findings,
            metadata,
        } = on_large_stack(|| read(&file)).map_err(|problem| OpenError {
            file_bytes: Some(file.bytes()),
            problem,
        })?;
        if !file.is_unchanged() {
            let problem = "artifact changed during inspection; evidence may be partial";
            findings.add(Impact::Images, "", problem);
        }
        let is_complete = contents.completion_state() == Some(CompletionState::Complete);
        let is_unfinished = has_unfinished_name(path);
        if is_complete && is_unfinished {
            let problem = "The recording is complete, but it was not published: \
                           its file still has the name of an unfinished one";
            findings.add(Impact::Note, "", problem);
        }
        let playback = playback(is_unfinished, &contents, &findings);
        if let Playback::PositionsUnknown(problem) = &playback {
            let problem = format!("Frame positions are unknown: {problem}");
            findings.add(Impact::Note, "", problem);
        }
        Ok(Self {
            file,
            container,
            contents,
            findings,
            metadata,
            is_published: is_complete && !is_unfinished,
            playback,
        })
    }

    /// Whether the recorder verified the file and then gave it its final name.
    /// This says nothing about losses.
    pub fn is_published(&self) -> bool {
        self.is_published
    }

    pub fn contents(&self) -> &Contents {
        &self.contents
    }

    pub fn findings(&self) -> &Findings {
        &self.findings
    }

    pub fn metadata_use(&self) -> MetadataUse {
        self.metadata
    }

    pub fn file_bytes(&self) -> u64 {
        self.file.bytes()
    }

    pub fn playback(&self) -> &Playback {
        &self.playback
    }

    /// Reads one image of a camera, both counted from 0 as in
    /// [`Contents::cameras`] and in the file. [`Timeline::image`] gives the image
    /// of a position.
    ///
    /// This reads no other image, checks all checksums, and fails rather than
    /// return samples that were never written.
    pub fn read_image(&self, camera: usize, image: u64) -> Result<Samples, FrameError> {
        let camera = self.contents.cameras.get(camera);
        let camera = camera.ok_or(FrameError::from("there is no such camera"))?;
        let images = camera.images.as_ref();
        let images = images.ok_or(FrameError::from("the images of this camera are unreadable"))?;
        let format = camera.pixel_format();
        let format = format.ok_or(FrameError::from("the pixel format is unknown"))?;
        let samples = images.read(&self.container, image, format)?;
        if self.file.is_unchanged() {
            Ok(samples)
        } else {
            Err("the recording changed after it was opened".into())
        }
    }

    /// How large the parts of the file are, uncompressed, that have to be read as a
    /// whole for an image of a camera. While one is decoded, it is in memory twice.
    pub fn chunk_bytes(&self, camera: usize) -> Option<u64> {
        let images = self.contents.cameras.get(camera)?.images.as_ref()?;
        Some(images.chunk_bytes())
    }

    /// The frames that the recorder waited for from a camera, in the order of
    /// their arrival. `clock` names the source of the wanted timestamps.
    pub fn observed_frames(
        &self,
        camera: usize,
        clock: &str,
    ) -> Result<Vec<ObservedFrame>, String> {
        let camera = self.contents.cameras.get(camera);
        let camera = camera.ok_or("there is no such camera")?;
        let group = format!("/Video/{}/observations", camera.group);
        let frames = observed::read(
            &mut Loader::new(&self.container, MetadataUse::default()),
            &group,
            clock,
        )
        .map_err(|error| error.to_string())?;
        let images = frames.iter().filter(|frame| frame.image.is_some()).count() as u64;
        if camera.stored_images.as_ref().map(|images| images.count) != Some(images) {
            return Err("the observations do not cover every stored image".into());
        }
        if self.file.is_unchanged() {
            Ok(frames)
        } else {
            Err("the recording changed after it was opened".into())
        }
    }

    /// What the system says about the file that is open, even if another one has
    /// taken its name.
    pub fn file_metadata(&self) -> io::Result<Metadata> {
        self.file.metadata()
    }

    /// The exact session file with which the recording can be repeated.
    pub fn effective_toml(&self) -> Result<String, String> {
        if !self.container.contains(EFFECTIVE_TOML) {
            return Err("recording has no embedded effective-session.toml".into());
        }
        let text = Loader::new(&self.container, MetadataUse::default())
            .text(EFFECTIVE_TOML)
            .map_err(|error| format!("invalid embedded effective-session.toml: {error}"))?;
        if text.is_empty() || text.contains('\0') {
            return Err("invalid embedded effective-session.toml".into());
        }
        let table = DeTable::parse(&text).map_err(|error| {
            // Without a copy of the line, which can be long.
            let start = error.span().map_or(0, |span| span.start);
            let line = 1 + text
                .bytes()
                .take(start)
                .filter(|&byte| byte == b'\n')
                .count();
            let problem = error.message();
            format!("invalid embedded effective-session.toml: line {line}: {problem}")
        })?;
        let version = table.get_ref().get("schema_version");
        if version.and_then(|version| integer(version.get_ref())) != Some(2) {
            return Err("unsupported effective-session.toml schema".into());
        }
        Ok(text)
    }
}

fn integer(value: &DeValue) -> Option<i64> {
    let DeValue::Integer(integer) = value else {
        return None;
    };
    i64::from_str_radix(integer.as_str(), integer.radix()).ok()
}

/// The recorder writes under such a name and changes it at the very end.
fn has_unfinished_name(path: &Path) -> bool {
    let is_unfinished = |path: &Path| {
        let stem = path.file_stem().unwrap_or_default().to_string_lossy();
        stem.to_ascii_lowercase().contains(".incomplete")
    };
    is_unfinished(path) || path.canonicalize().is_ok_and(|path| is_unfinished(&path))
}

fn playback(is_unfinished: bool, contents: &Contents, findings: &Findings) -> Playback {
    if is_unfinished {
        return Playback::Unpublished("unfinished publication (.incomplete file)");
    }
    match contents.completion_state() {
        Some(CompletionState::Complete) => {}
        Some(_) => return Playback::Unpublished("recording publication is not complete"),
        None => {}
    }
    if let Some(finding) = findings.against_images() {
        return Playback::Refused(finding.to_string());
    }
    match Timeline::new(contents) {
        Ok(timeline) => Playback::Ready(timeline),
        Err(problem) => Playback::PositionsUnknown(problem),
    }
}

fn on_large_stack<T: Send>(
    work: impl FnOnce() -> Result<T, OpenProblem> + Send,
) -> Result<T, OpenProblem> {
    thread::scope(|scope| {
        let thread = thread::Builder::new()
            .name("open recording".into())
            .stack_size(LOADING_STACK_BYTES)
            .spawn_scoped(scope, work);
        match thread.map(|thread| thread.join()) {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(OpenProblem::Unreadable(
                "the reader failed on damaged data".into(),
            )),
            Err(error) => Err(OpenProblem::File(error)),
        }
    })
}

fn read(file: &Arc<PinnedFile>) -> Result<Loaded, OpenProblem> {
    let mut used = MetadataUse::default();
    let mut container = Container::open(file, &mut used)?;
    if let Some(found) = other_layout(&mut container, &mut used)? {
        return Err(OpenProblem::UnsupportedLayout(found));
    }
    container.index(&mut used)?;
    let (contents, loader) = load(&container, used);
    let (findings, metadata) = (loader.findings, loader.used);
    Ok(Loaded {
        container,
        contents,
        findings,
        metadata,
    })
}

fn other_layout(
    container: &mut Container,
    used: &mut MetadataUse,
) -> Result<Option<FoundLayout>, OpenProblem> {
    let has = |name| container.has_root(name);
    if !has("Video") {
        return Ok(Some(if has("recording") && has("cameras") {
            FoundLayout::BeforeVersions
        } else {
            FoundLayout::Foreign
        }));
    }
    container.enter("Video", used)?;
    let marker = |name| marker(container, name);
    let (source, version) = (marker("source"), marker("cam_recorder_schema_version"));
    let expected = (
        Ok(Value::Text(SOURCE.into())),
        Ok(Value::Integer(SCHEMA_VERSION)),
    );
    if (&source, &version) == (&expected.0, &expected.1) {
        return Ok(None);
    }
    let shown = |value| match value {
        Ok(Value::Text(text)) => format!("{text:?}"),
        Ok(Value::Integer(number)) => number.to_string(),
        Ok(_) => "of another type".into(),
        Err(problem) => String::from(problem),
    };
    Ok(Some(FoundLayout::Marked {
        source: shown(source),
        version: shown(version),
    }))
}

/// A short text or an integer that identifies the layout.
fn marker(container: &Container, name: &str) -> Result<Value, &'static str> {
    let attribute = container.attribute("/Video", name).map_err(|_| "missing")?;
    let short = matches!(
        attribute.element,
        Element::Text { bytes: ..=128, .. } | Element::Unsigned { .. } | Element::Signed { .. }
    );
    if !short || !attribute.shape.is_empty() {
        return Err("of another type");
    }
    loader::attribute(container, "/Video", name).map_err(|_| "unreadable")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_while_the_file_is_read_makes_the_images_uncertain() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/valid.h5");
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("a.h5");
        std::fs::write(&path, std::fs::read(fixture).unwrap()).unwrap();
        let file = Arc::new(PinnedFile::open(&path).unwrap());
        let writer = std::fs::File::options().write(true).open(&path).unwrap();
        writer.set_modified(std::time::UNIX_EPOCH).unwrap();
        let recording = Recording::of_file(&path, file).unwrap();
        let problem = "artifact changed during inspection; evidence may be partial";
        assert_eq!(recording.playback(), &Playback::Refused(problem.into()),);
    }
}
