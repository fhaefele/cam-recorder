use crate::{
    budget::MetadataUse,
    container::{Container, Element, Unreadable},
    contents::{CompletionState, Contents},
    file::PinnedFile,
    file_state::FileState,
    findings::{Findings, Impact},
    images::{FrameError, ImageBuffer, Images, Samples},
    load::load,
    loader::{self, Loader},
    observed::{self, ObservedFrame},
    timeline::Timeline,
    value::Value,
};
use cam_recorder_model::PixelFormat;
use std::{fmt, io, ops::Range, path::Path, sync::Arc, thread};

/// The layout version that this program reads and writes.
pub const SCHEMA_VERSION: i128 = 4;
const SOURCE: &str = "cam-recorder";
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
    images: Result<Vec<Images>, FrameError>,
    name: Name,
    playback: Playback,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Name {
    Final,
    Temporary,
    // An alias or another name that already prevents publication. Only the
    // actual temporary file may be read with a damaged index.
    Unpublished,
}

/// Whether the images can be shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Playback {
    /// All images have a known position. Single ones can still be unreadable,
    /// which [`Recording::read_image`] says for each.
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
    /// Not HDF5, damaged, with objects that no recording has, or changed while it
    /// was read.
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

impl From<io::Error> for OpenError {
    /// For a file that could not be opened.
    fn from(error: io::Error) -> Self {
        Self {
            file_bytes: None,
            problem: OpenProblem::File(error),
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
    images: Vec<Option<Images>>,
    findings: Findings,
    metadata: MetadataUse,
}

impl Recording {
    /// Reads and checks everything but the images.
    pub fn open(path: &Path) -> Result<Self, OpenError> {
        let resolved = path.canonicalize().map_err(OpenError::from)?;
        Self::open_resolved(path, &resolved)
    }

    /// Like [`open`](Self::open), but refuses a damaged index of images also in an
    /// unfinished recording. For the writer, whose file must still open after it got
    /// its final name.
    pub fn open_intact(path: &Path) -> Result<Self, OpenError> {
        let resolved = path.canonicalize().map_err(OpenError::from)?;
        let (file, name) = pin(path, &resolved)?;
        Self::of_file(file, name, false)
    }

    /// Like [`open`](Self::open), but fails if the path is a link.
    pub fn open_no_link(path: &Path) -> Result<Self, OpenError> {
        Self::open_resolved(path, path)
    }

    /// `resolved` is where the links in `path` lead to. A link that somebody
    /// changes in the meantime cannot combine the content of one file with the
    /// name of another one, because nobody follows it again, and a new link in the
    /// place of the file is refused.
    pub(crate) fn open_resolved(path: &Path, resolved: &Path) -> Result<Self, OpenError> {
        let (file, name) = pin(path, resolved)?;
        Self::of_file(file, name, name == Name::Temporary)
    }

    /// Fails if the file changes meanwhile, because the parts that were read can
    /// then belong to different recordings.
    fn of_file(file: Arc<PinnedFile>, name: Name, recover: bool) -> Result<Self, OpenError> {
        let loaded = on_large_stack(|| read(&file, recover));
        // A change can also be the reason of an error.
        let unchanged = file.require_unchanged();
        let unchanged = unchanged.map_err(|change| OpenProblem::Unreadable(change.into()));
        let Loaded {
            container,
            contents,
            images,
            mut findings,
            metadata,
        } = unchanged.and(loaded).map_err(|problem| OpenError {
            file_bytes: Some(file.bytes()),
            problem,
        })?;
        let is_complete = contents.completion_state() == Some(CompletionState::Complete);
        if is_complete && name != Name::Final {
            let problem = "The recording is complete, but it was not published: \
                           its file still has the name of an unfinished one";
            findings.add(Impact::Note, "", problem);
        }
        let playback = playback(name, &contents, &findings);
        if name == Name::Final
            && let Playback::PositionsUnknown(problem) = &playback
        {
            let problem = format!("Frame positions are unknown: {problem}");
            findings.add(Impact::Note, "", problem);
        }
        Ok(Self {
            file,
            container,
            contents,
            images: readable(images, &findings),
            findings,
            metadata,
            name,
            playback,
        })
    }

    /// Whether the recorder verified the file and then gave it its final name.
    /// This says nothing about losses.
    pub fn is_published(&self) -> bool {
        let is_complete = self.contents.completion_state() == Some(CompletionState::Complete);
        is_complete && self.name == Name::Final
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
        if self.name != Name::Final {
            return &Playback::Unpublished("unfinished publication (.incomplete file)");
        }
        &self.playback
    }

    /// For an explicitly opened temporary file, allow inspection of the
    /// surviving images without treating the recording as published.
    pub fn playback_including_unfinished(&self) -> &Playback {
        &self.playback
    }

    /// Reads one image of a camera, both counted from 0 as in
    /// [`Contents::cameras`] and in the file. [`Timeline::image`] gives the image
    /// of a position.
    ///
    /// This reads no other image, checks all checksums, and fails rather than
    /// return samples that were never written. It always fails if a finding has
    /// [`Impact::Images`].
    pub fn read_image(&self, camera: usize, image: u64) -> Result<Samples, FrameError> {
        let mut buffer = ImageBuffer::default();
        self.read_image_into(camera, image, &mut buffer)?;
        Ok(buffer.samples)
    }

    /// Like [`Self::read_image`], reusing the space for previous images.
    pub fn read_image_into<'a>(
        &self,
        camera: usize,
        image: u64,
        buffer: &'a mut ImageBuffer,
    ) -> Result<&'a Samples, FrameError> {
        self.with_image(camera, image, |images, format| {
            images.read(&self.container, image, format, buffer)
        })?;
        Ok(&buffer.samples)
    }

    /// Compares the image with rows supplied by the caller, without assembling
    /// a whole frame for full-width Mono8 chunks. The expected shape is
    /// (width, height, pixel format). Fill each requested range of rows in
    /// order, with two-byte samples right-aligned and little-endian.
    pub fn matches_image(
        &self,
        camera: usize,
        image: u64,
        shape: (usize, usize, PixelFormat),
        buffer: &mut ImageBuffer,
        copy: impl FnMut(Range<usize>, &mut [u8]),
    ) -> Result<bool, FrameError> {
        self.with_image(camera, image, |images, format| {
            if shape != (images.width as usize, images.height as usize, format) {
                return Ok(false);
            }
            images.matches(&self.container, image, format, buffer, copy)
        })
    }

    fn with_image<T>(
        &self,
        camera: usize,
        image: u64,
        read: impl FnOnce(&Images, PixelFormat) -> Result<T, FrameError>,
    ) -> Result<T, FrameError> {
        let images = self.images.as_ref().map_err(Clone::clone)?;
        let found = images.get(camera).zip(self.contents.cameras.get(camera));
        let (images, camera) = found.ok_or(FrameError::from("there is no such camera"))?;
        let format = camera.pixel_format();
        let format = format.ok_or(FrameError::from("the pixel format is unknown"))?;
        let read = images
            .check_read(&self.container, image, format)
            .and_then(|()| read(images, format));
        // A change can also be the reason of an error.
        self.file.require_unchanged()?;
        read
    }

    /// How large the parts of the file are, uncompressed, that have to be read as a
    /// whole for an image of a camera. While one is decoded, it is in memory twice.
    pub fn chunk_bytes(&self, camera: usize) -> Option<u64> {
        let images = self.images.as_ref().ok()?.get(camera)?;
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
        self.file.require_unchanged()?;
        Ok(frames)
    }

    /// What the system said about the file before it was read.
    pub fn file_state(&self) -> FileState {
        self.file.state()
    }

    /// Whether nothing at all happened to the file since then. The other methods
    /// accept that it was deleted, but that could hide an earlier change.
    pub fn is_untouched(&self) -> bool {
        let now = self.file.state_now();
        now.is_ok_and(|now| now == self.file.state())
    }

    /// Reads the open file as it is now, wherever it was moved to and even if it
    /// was deleted.
    pub fn open_again(&self) -> Result<Self, OpenError> {
        let recover = self.name == Name::Temporary;
        Self::of_file(Arc::new(self.file.again()?), self.name, recover)
    }

    /// The exact session file with which the recording can be repeated. Fails if
    /// it does not have the applied settings, or if the recording changed since it
    /// was opened.
    pub fn effective_toml(&self) -> Result<String, String> {
        self.file.require_unchanged()?;
        match &self.contents.configuration.session_file {
            Some(Ok(text)) => Ok(text.clone()),
            Some(Err(problem)) => Err(problem.to_string()),
            None => Err("recording has no embedded effective-session.toml".into()),
        }
    }
}

/// The images of all cameras. They only exist if it is certain which image is
/// which, so that nobody can read the wrong one.
fn readable(images: Vec<Option<Images>>, findings: &Findings) -> Result<Vec<Images>, FrameError> {
    if let Some(finding) = findings.against_images() {
        return Err(FrameError(finding.to_string()));
    }
    let images: Option<_> = images.into_iter().collect();
    images.ok_or("the images of a camera are unreadable".into())
}

/// The recorder writes under such a name and changes it at the very end.
fn has_unfinished_name(path: &Path) -> bool {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    stem.to_ascii_lowercase().contains(".incomplete")
}

fn playback(name: Name, contents: &Contents, findings: &Findings) -> Playback {
    if name == Name::Unpublished {
        return Playback::Unpublished("unfinished publication (.incomplete file)");
    }
    match contents.completion_state() {
        Some(CompletionState::Complete) => {}
        Some(CompletionState::Incomplete) if name == Name::Temporary => {}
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

fn pin(path: &Path, resolved: &Path) -> Result<(Arc<PinnedFile>, Name), OpenError> {
    let file = PinnedFile::open(resolved)?;
    let name = if resolved
        .file_name()
        .is_some_and(|name| name.as_encoded_bytes().ends_with(b".incomplete.h5"))
    {
        Name::Temporary
    } else if [path, resolved].into_iter().any(has_unfinished_name) {
        Name::Unpublished
    } else {
        Name::Final
    };
    Ok((Arc::new(file), name))
}

fn read(file: &Arc<PinnedFile>, recover: bool) -> Result<Loaded, OpenProblem> {
    let mut used = MetadataUse::default();
    let mut container = Container::open(file, &mut used, recover)?;
    if let Some(found) = other_layout(&mut container, &mut used)? {
        return Err(OpenProblem::UnsupportedLayout(found));
    }
    container.index(&mut used)?;
    let (contents, images, loader) = load(&container, used);
    let (findings, metadata) = (loader.findings, loader.used);
    Ok(Loaded {
        container,
        contents,
        images,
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
    fn a_file_that_changes_while_it_is_read_is_not_opened() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/valid.h5");
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("a.h5");
        std::fs::write(&path, std::fs::read(fixture).unwrap()).unwrap();
        let file = Arc::new(PinnedFile::open(&path).unwrap());
        let writer = std::fs::File::options().write(true).open(&path).unwrap();
        writer.set_modified(std::time::UNIX_EPOCH).unwrap();
        let bytes = file.bytes();
        let change = "the recording changed after it was opened, open it again";
        let error = Recording::of_file(file, Name::Final, false).err().unwrap();
        assert_eq!(error.to_string(), change);
        assert_eq!(error.file_bytes, Some(bytes));

        // What is wrong with the new content is not the reason.
        let file = Arc::new(PinnedFile::open(&path).unwrap());
        std::fs::write(&path, vec![0; bytes as usize + 1]).unwrap();
        let error = Recording::of_file(file, Name::Final, false).err().unwrap();
        assert_eq!(error.to_string(), change);
    }

    /// As if somebody changed the link after it was followed.
    #[cfg(unix)]
    #[test]
    fn the_name_is_that_of_the_file_with_the_content() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
        let directory = tempfile::tempdir().unwrap();
        let [unfinished, finished, link] =
            ["run.incomplete.h5", "other.h5", "current.h5"].map(|name| directory.path().join(name));
        std::fs::copy(fixtures.join("dropped-frame.h5"), &unfinished).unwrap();
        std::fs::copy(fixtures.join("valid.h5"), &finished).unwrap();
        std::os::unix::fs::symlink(&finished, &link).unwrap();
        let recording = Recording::open_resolved(&link, &unfinished).unwrap();
        assert_eq!(recording.contents().valid(), Some(false));
        assert_eq!(
            Recording::open(&link).unwrap().contents().valid(),
            Some(true)
        );
        assert!(!recording.is_published());
        assert!(matches!(recording.playback(), Playback::Unpublished(_)));

        let link = directory.path().join("link.incomplete.h5");
        std::os::unix::fs::symlink(&finished, &link).unwrap();
        assert!(!Recording::open(&link).unwrap().is_published());
        assert!(Recording::open(&finished).unwrap().is_published());

        let resolved = finished.canonicalize().unwrap();
        std::fs::remove_file(&finished).unwrap();
        std::os::unix::fs::symlink(&unfinished, &finished).unwrap();
        let error = Recording::open_resolved(&finished, &resolved)
            .err()
            .unwrap();
        let problem = "the recording was replaced by a link while it was opened, open it again";
        assert_eq!(error.to_string(), problem);
    }
}
