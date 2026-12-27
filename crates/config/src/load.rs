//! Reading a session file and finding its recording directory.

use std::{
    error::Error,
    ffi::OsString,
    fmt, fs,
    fs::{File, Metadata},
    io,
    io::Read as _,
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _},
    path::{self, Component, Path, PathBuf},
};

use crate::{
    MAX_DOCUMENT_BYTES,
    error::ConfigError,
    parse,
    session::{DeclaredSession, RequestedSession},
};

const MAX_SYMLINKS: usize = 40;

/// A session together with the file it was read from.
#[derive(Clone, Debug, PartialEq)]
pub struct LoadedSession {
    /// The absolute path of the file, without symbolic links.
    pub path: PathBuf,
    /// The absolute path that was given, which can lead to the file through links.
    pub opened: PathBuf,
    /// The exact content of the file.
    pub source: Vec<u8>,
    pub session: RequestedSession,
}

/// Reads the session file at `path`, which must be a regular file with a UTF-8
/// path.
///
/// A leading `~` is a name like any other here. The command that takes the path
/// from the operator expands it to the home directory.
///
/// Besides the file this looks at the symbolic links in `path` and in the
/// recording directory, because the hash of a session covers the real path. The
/// recording directory need not exist, and nothing is created.
///
/// A successful load equals a load at one moment: the session comes from one
/// unchanged file, and at the end `path` still leads to that file. Otherwise the
/// problem is [`LoadProblem::Changed`]. Two changes are not noticed. One is
/// undone again within the load. The other replaces a directory by one with a
/// hard link to the same file, and then the result equals a load just before it.
pub fn load(path: &Path) -> Result<LoadedSession, LoadError> {
    load_then(path, None, || ())
}

impl LoadedSession {
    /// Reads the file again while the session runs.
    ///
    /// The session keeps the recording directory that it found at the start, unless the
    /// file names another one now. Links in its path are not followed again, so they can
    /// lead elsewhere or be broken.
    pub fn load_again(&self) -> Result<Self, LoadError> {
        load_then(&self.opened, Some(self), || ())
    }
}

/// Loads a session and runs `before_check` just before the check for changes.
fn load_then(
    path: &Path,
    running: Option<&LoadedSession>,
    before_check: impl FnOnce(),
) -> Result<LoadedSession, LoadError> {
    let fail = |path: &Path, problem| LoadError {
        path: path.to_owned(),
        problem,
    };
    let resolved = check_utf8(path)
        .and_then(|()| fs::canonicalize(path))
        .map_err(|error| fail(path, error.into()))?;
    let opened = path::absolute(path).map_err(|error| fail(path, error.into()))?;
    let (file, before) = open_regular(&resolved).map_err(|problem| fail(&resolved, problem))?;
    let loaded = read_session(&resolved, opened, file, &before, running);
    before_check();
    // This comes last and also decides about errors, because a file in the
    // middle of an edit can have any mistake.
    let same_path = fs::canonicalize(path).is_ok_and(|again| again == resolved);
    let same_file = fs::metadata(&resolved).is_ok_and(|now| version(&now) == version(&before));
    if same_path && same_file {
        loaded.map_err(|problem| fail(&resolved, problem))
    } else {
        Err(fail(&resolved, LoadProblem::Changed))
    }
}

/// Reads the opened file at `path` and finds its recording directory.
fn read_session(
    path: &Path,
    opened: PathBuf,
    file: File,
    before: &Metadata,
    running: Option<&LoadedSession>,
) -> Result<LoadedSession, LoadProblem> {
    let mut source = Vec::new();
    file.take(MAX_DOCUMENT_BYTES as u64 + 1)
        .read_to_end(&mut source)?;
    if source.len() > MAX_DOCUMENT_BYTES {
        let size = usize::try_from(before.len()).unwrap_or(usize::MAX);
        parse::check_size(size.max(source.len()))?;
    }
    let declared = DeclaredSession::parse(&source)?;
    let found_before = running.filter(|running| {
        let before = DeclaredSession::parse(&running.source);
        running.path == path
            && before.is_ok_and(|before| before.directory() == declared.directory())
    });
    let directory = match found_before {
        Some(running) => running.session.directory().to_owned(),
        None => {
            let base = path.parent().unwrap_or(Path::new("/"));
            real_path(&base.join(declared.directory()))
                .map_err(|error| ConfigError::new("recording.directory", error))?
        }
    };
    Ok(LoadedSession {
        path: path.to_owned(),
        opened,
        source,
        session: declared.with_directory(&directory)?,
    })
}

/// A session file that could not be used.
#[derive(Debug)]
pub struct LoadError {
    pub path: PathBuf,
    pub problem: LoadProblem,
}

#[derive(Debug)]
pub enum LoadProblem {
    Read(io::Error),
    /// Another program wrote, moved or replaced the file at the same time.
    Changed,
    Config(ConfigError),
}

impl From<io::Error> for LoadProblem {
    fn from(error: io::Error) -> Self {
        Self::Read(error)
    }
}

impl From<ConfigError> for LoadProblem {
    fn from(error: ConfigError) -> Self {
        Self::Config(error)
    }
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: ", self.path.display())?;
        match &self.problem {
            LoadProblem::Read(error) => error.fmt(f),
            LoadProblem::Changed => f.write_str("changed while it was read, try again"),
            LoadProblem::Config(error) => error.fmt(f),
        }
    }
}

impl Error for LoadError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        // The message already contains the one of the problem itself.
        match &self.problem {
            LoadProblem::Read(error) => error.source(),
            LoadProblem::Changed => None,
            LoadProblem::Config(error) => error.source(),
        }
    }
}

fn check_utf8(path: &Path) -> io::Result<()> {
    match path.to_str() {
        Some(_) => Ok(()),
        None => Err(invalid_input("the path is not UTF-8")),
    }
}

fn invalid_input(problem: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, problem)
}

/// Opens the file and returns its state before anything is read from it.
fn open_regular(path: &Path) -> Result<(File, Metadata), LoadProblem> {
    check_utf8(path)?;
    // The kind is checked on the opened file, so that nothing can take its place
    // in between. Without O_NONBLOCK, opening a FIFO waits for a writer, and
    // without O_NOCTTY a terminal could take over the process.
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .map_err(|error| match error.raw_os_error() {
            // The path had no links when it was resolved.
            Some(libc::ELOOP) => LoadProblem::Changed,
            _ => LoadProblem::Read(error),
        })?;
    let before = file.metadata()?;
    if before.is_file() {
        Ok((file, before))
    } else {
        Err(invalid_input("not a regular file").into())
    }
}

/// Differs between two states of a file unless they are the same.
fn version(file: &Metadata) -> [i128; 5] {
    let nanoseconds =
        |seconds: i64, rest: i64| i128::from(seconds) * 1_000_000_000 + i128::from(rest);
    [
        file.dev().into(),
        file.ino().into(),
        file.size().into(),
        nanoseconds(file.mtime(), file.mtime_nsec()),
        nanoseconds(file.ctime(), file.ctime_nsec()),
    ]
}

/// Follows all symbolic links of an absolute path whose end need not exist.
///
/// Going up with `..` from something that exists but is not a directory is an
/// error, because the system would refuse that path as well.
fn real_path(path: &Path) -> io::Result<PathBuf> {
    let mut pending = steps(path);
    let mut resolved = PathBuf::from("/");
    let mut links = 0;
    while let Some(step) = pending.pop() {
        match step {
            Step::Root => resolved = PathBuf::from("/"),
            Step::Up => {
                match fs::metadata(&resolved) {
                    Ok(found) if found.is_dir() => {}
                    Ok(_) => return Err(io::ErrorKind::NotADirectory.into()),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
                resolved.pop();
            }
            Step::Down(name) => {
                resolved.push(name);
                // This fails for everything but a link. What cannot be inspected
                // is reported when it is opened.
                if let Ok(target) = fs::read_link(&resolved) {
                    links += 1;
                    if links > MAX_SYMLINKS {
                        return Err(io::Error::other("too many levels of symbolic links"));
                    }
                    resolved.pop();
                    pending.extend(steps(&target));
                }
            }
        }
    }
    Ok(resolved)
}

enum Step {
    Root,
    Up,
    Down(OsString),
}

/// The components of a path with the first one last.
fn steps(path: &Path) -> Vec<Step> {
    path.components()
        .rev()
        .filter_map(|component| match component {
            Component::RootDir => Some(Step::Root),
            Component::ParentDir => Some(Step::Up),
            Component::Normal(name) => Some(Step::Down(name.to_owned())),
            Component::CurDir | Component::Prefix(_) => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::symlink,
        time::{Duration, SystemTime},
    };

    /// The directories `a` and `b`, each with a session file of the same size
    /// that records to `data` next to it, and a link to the one in `a`.
    struct Files {
        _directory: tempfile::TempDir,
        root: PathBuf,
        a: PathBuf,
        b: PathBuf,
        current: PathBuf,
    }

    fn session(board: &str, directory: &str) -> String {
        include_str!("../tests/data/two-cameras.toml")
            .replace("board-7", board)
            .replace("/srv/session/recordings", directory)
    }

    impl Files {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let root = fs::canonicalize(directory.path()).unwrap();
            for name in ["a", "b"] {
                fs::create_dir(root.join(name)).unwrap();
                let file = root.join(name).join("session.toml");
                fs::write(file, session(name, "data")).unwrap();
            }
            let current = root.join("current.toml");
            symlink("a/session.toml", &current).unwrap();
            Self {
                _directory: directory,
                a: root.join("a/session.toml"),
                b: root.join("b/session.toml"),
                current,
                root,
            }
        }

        /// Moves the directory `a` away without touching the file in it.
        fn move_a_away(&self) -> PathBuf {
            let moved = self.root.join("moved");
            fs::rename(self.root.join("a"), &moved).unwrap();
            moved
        }
    }

    /// Loads through the link while `change` happens before the final check.
    fn load_during(files: &Files, change: impl FnOnce(&Files)) -> Result<PathBuf, LoadProblem> {
        load_then(&files.current, None, || change(files))
            .map(|loaded| loaded.session.directory().to_owned())
            .map_err(|error| error.problem)
    }

    fn assert_refused(change: impl FnOnce(&Files)) {
        let result = load_during(&Files::new(), change);
        assert!(matches!(result, Err(LoadProblem::Changed)), "{result:?}");
    }

    #[test]
    fn a_file_that_is_written_during_a_load_is_refused() {
        let files = Files::new();
        let unchanged = load_during(&files, |_| ()).unwrap();
        assert_eq!(unchanged, files.root.join("a/data"));

        assert_refused(|files| fs::write(&files.a, "longer".repeat(1000)).unwrap());
        assert_refused(|files| {
            fs::write(&files.a, session("c", "data")).unwrap();
            let file = File::options().write(true).open(&files.a).unwrap();
            file.set_modified(SystemTime::now() + Duration::from_secs(5))
                .unwrap();
        });
    }

    #[test]
    fn a_file_that_is_replaced_during_a_load_is_refused() {
        assert_refused(|files| fs::rename(&files.b, &files.a).unwrap());
        assert_refused(|files| fs::remove_file(&files.a).unwrap());
        // The file that was read stays as it is from here on.
        assert_refused(|files| {
            files.move_a_away();
            fs::rename(files.root.join("b"), files.root.join("a")).unwrap();
        });
        assert_refused(|files| symlink(files.move_a_away(), files.root.join("a")).unwrap());
        assert_refused(|files| {
            files.move_a_away();
            symlink("b", files.root.join("a")).unwrap();
            symlink(&files.root, files.root.join("b/data")).unwrap();
        });
    }

    #[test]
    fn a_given_path_that_leads_elsewhere_after_a_load_is_refused() {
        assert_refused(|files| fs::rename(&files.b, &files.current).unwrap());
        assert_refused(|files| {
            fs::remove_file(&files.current).unwrap();
            symlink("b/session.toml", &files.current).unwrap();
        });
    }

    #[test]
    fn a_mistake_in_a_file_that_changes_is_not_reported() {
        for mistake in [
            session("a", "~/data"),
            session("a", "session.toml/../data"),
            "x".repeat(MAX_DOCUMENT_BYTES + 1),
        ] {
            let files = Files::new();
            fs::write(&files.a, mistake).unwrap();
            let kept = load_during(&files, |_| ());
            assert!(matches!(kept, Err(LoadProblem::Config(_))), "{kept:?}");
            let corrected = load_during(&files, |files| {
                fs::write(&files.a, session("a", "data, corrected")).unwrap();
            });
            assert!(
                matches!(corrected, Err(LoadProblem::Changed)),
                "{corrected:?}"
            );
        }
    }

    #[test]
    fn a_resolved_path_that_became_a_link_is_not_opened() {
        let files = Files::new();
        let link = files.root.join("a/link");
        for target in [&files.b, &files.root] {
            symlink(target, &link).unwrap();
            assert!(matches!(open_regular(&link), Err(LoadProblem::Changed)));
            fs::remove_file(&link).unwrap();
        }
    }
}
