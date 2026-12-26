use crate::{
    container::{Container, Element, Owner, Unreadable},
    contents::{CompletionState, Contents},
    file::PinnedFile,
    findings::{Findings, Impact},
    images::{FrameError, Samples},
    load::load,
    loader::{Loader, MetadataUse},
    observed::{self, ObservedFrame},
    timeline::Timeline,
    value::Value,
};
use std::{fmt, fs::Metadata, io, path::Path, thread};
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
    file: PinnedFile,
    container: Container,
    contents: Contents,
    findings: Findings,
    metadata: MetadataUse,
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
        let opened = PinnedFile::open(path, |path| on_large_stack(|| read(path)));
        let (file, loaded) = opened.map_err(|error| OpenError {
            file_bytes: None,
            problem: OpenProblem::File(error),
        })?;
        let Loaded {
            container,
            contents,
            mut findings,
            metadata,
        } = loaded.map_err(|problem| OpenError {
            file_bytes: Some(file.bytes()),
            problem,
        })?;
        if !file.is_unchanged() {
            let problem = "artifact changed during inspection; evidence may be partial";
            findings.add(Impact::Images, "", problem);
        }
        let playback = playback(path, &contents, &findings);
        if let Playback::PositionsUnknown(problem) = &playback
            && findings.errors().next().is_none()
        {
            let problem = format!("Frame positions are unknown: {problem}");
            findings.add(Impact::Note, "", problem);
        }
        Ok(Self {
            file,
            container,
            contents,
            findings,
            metadata,
            playback,
        })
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
        let samples = images.read(&self.container, image)?;
        if self.file.is_unchanged() {
            Ok(samples)
        } else {
            Err("the recording changed after it was opened".into())
        }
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
        let frames = observed::read(&mut Loader::new(&self.container), &group, clock)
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
        let text = Loader::new(&self.container)
            .text(EFFECTIVE_TOML)
            .map_err(|error| format!("invalid embedded effective-session.toml: {error}"))?;
        if text.is_empty() || text.contains('\0') {
            return Err("invalid embedded effective-session.toml".into());
        }
        let table = DeTable::parse(&text)
            .map_err(|error| format!("invalid embedded effective-session.toml: {error}"))?;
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

fn playback(path: &Path, contents: &Contents, findings: &Findings) -> Playback {
    let is_unfinished = |path: &Path| {
        let stem = path.file_stem().unwrap_or_default();
        stem.to_string_lossy().contains(".incomplete")
    };
    if is_unfinished(path) || path.canonicalize().is_ok_and(|path| is_unfinished(&path)) {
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

fn read(path: &Path) -> Result<Loaded, OpenProblem> {
    let mut container = Container::open(path)?;
    // Another layout may contain things that `index` refuses.
    if let Some(found) = other_layout(&container)? {
        return Err(OpenProblem::UnsupportedLayout(found));
    }
    container.index()?;
    let (contents, loader) = load(&container);
    let (findings, metadata) = (loader.findings, loader.used);
    Ok(Loaded {
        container,
        contents,
        findings,
        metadata,
    })
}

fn other_layout(container: &Container) -> Result<Option<FoundLayout>, OpenProblem> {
    let names = container.root_names()?;
    let has = |name: &str| names.iter().any(|stored| stored == name);
    if !has("Video") {
        return Ok(Some(if has("recording") && has("cameras") {
            FoundLayout::BeforeVersions
        } else {
            FoundLayout::Foreign
        }));
    }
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
    let owner = Owner::Group("/Video");
    let attribute = container.attribute(owner, name).map_err(|_| "missing")?;
    let short = matches!(
        attribute.element,
        Element::Text { bytes: ..=128, .. } | Element::Unsigned { .. } | Element::Signed { .. }
    );
    if !short || !attribute.shape.is_empty() {
        return Err("of another type");
    }
    let value = Loader::new(container).attribute(owner, name);
    value.map_err(|_| "unreadable")
}
