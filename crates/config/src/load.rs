//! Reading a session file and finding its recording directory.

use std::{
    error::Error,
    ffi::OsString,
    fmt, fs,
    fs::{File, Metadata},
    io,
    io::Read as _,
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _},
    path::{Component, Path, PathBuf},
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
pub fn load(path: &Path) -> Result<LoadedSession, LoadError> {
    let fail = |path: &Path, problem| LoadError {
        path: path.to_owned(),
        problem,
    };
    check_utf8(path).map_err(|error| fail(path, error.into()))?;
    let resolved = fs::canonicalize(path).map_err(|error| fail(path, error.into()))?;
    let source = check_utf8(&resolved)
        .map_err(LoadProblem::from)
        .and_then(|()| read_unchanged(&resolved, || ()))
        .map_err(|problem| fail(&resolved, problem))?;
    let session = DeclaredSession::parse(&source)
        .and_then(|declared| {
            let base = resolved.parent().unwrap_or(Path::new("/"));
            let directory = real_path(base, declared.directory())
                .map_err(|error| ConfigError::new("recording.directory", error))?;
            declared.with_directory(&directory)
        })
        .map_err(|error| fail(&resolved, error.into()))?;
    Ok(LoadedSession {
        path: resolved,
        source,
        session,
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

/// Reads the regular file at `path`, which must not contain symbolic links.
///
/// The recording directory is found from `path`, so the content must come from
/// there and not from a file that a new link leads to. `after_reading` runs
/// between reading and the check for changes.
fn read_unchanged(path: &Path, after_reading: impl FnOnce()) -> Result<Vec<u8>, LoadProblem> {
    let (mut file, before) = open_regular(path)?;
    let mut content = Vec::new();
    file.by_ref()
        .take(MAX_DOCUMENT_BYTES as u64 + 1)
        .read_to_end(&mut content)?;
    if content.len() > MAX_DOCUMENT_BYTES {
        let size = usize::try_from(before.len()).unwrap_or(usize::MAX);
        parse::check_size(size.max(content.len()))?;
    }
    after_reading();
    // Finding the state from before at the path also shows that the opened file
    // is still the one with this name and was not written.
    if fs::canonicalize(path)? == path && version(&fs::metadata(path)?) == version(&before) {
        Ok(content)
    } else {
        Err(LoadProblem::Changed)
    }
}

/// Opens the file and returns its state before anything is read from it.
fn open_regular(path: &Path) -> Result<(File, Metadata), LoadProblem> {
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

/// Follows all symbolic links of `path`, whose end need not exist. A relative
/// path starts at `base`, which must be absolute and free of links.
///
/// `base` is taken as it is. Looking at it again could follow a link that has
/// replaced a directory since, and leave the place the session file came from.
///
/// Going up with `..` from something that exists but is not a directory is an
/// error, because the system would refuse that path as well.
fn real_path(base: &Path, path: &Path) -> io::Result<PathBuf> {
    let mut pending = steps(path);
    let mut resolved = base.to_owned();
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

    /// The directories `a` and `b`, each with a session file of the same size.
    struct Files {
        _directory: tempfile::TempDir,
        root: PathBuf,
        a: PathBuf,
        b: PathBuf,
    }

    impl Files {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let root = fs::canonicalize(directory.path()).unwrap();
            for name in ["a", "b"] {
                fs::create_dir(root.join(name)).unwrap();
                fs::write(root.join(name).join("session.toml"), format!("in {name}")).unwrap();
            }
            Self {
                _directory: directory,
                a: root.join("a/session.toml"),
                b: root.join("b/session.toml"),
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

    /// Reads the file in `a` while `change` happens after its content was read.
    fn read_a_during(change: impl FnOnce(&Files)) -> Result<Vec<u8>, LoadProblem> {
        let files = Files::new();
        read_unchanged(&files.a, || change(&files))
    }

    /// Reads the file in `a` after `change` happened to the resolved path.
    fn read_a_after(change: impl FnOnce(&Files)) -> Result<Vec<u8>, LoadProblem> {
        let files = Files::new();
        change(&files);
        read_unchanged(&files.a, || ())
    }

    fn assert_changed(result: Result<Vec<u8>, LoadProblem>) {
        assert!(matches!(result, Err(LoadProblem::Changed)), "{result:?}");
    }

    #[test]
    fn a_file_that_is_written_while_it_is_read_is_refused() {
        assert_eq!(read_a_during(|_| ()).unwrap(), b"in a");
        assert_changed(read_a_during(|files| {
            fs::write(&files.a, "in a, longer").unwrap()
        }));
        assert_changed(read_a_during(|files| {
            fs::write(&files.a, "in A").unwrap();
            let file = File::options().write(true).open(&files.a).unwrap();
            file.set_modified(SystemTime::now() + Duration::from_secs(5))
                .unwrap();
        }));
    }

    #[test]
    fn a_file_that_is_replaced_while_it_is_read_is_refused() {
        assert_changed(read_a_during(|files| {
            fs::rename(&files.b, &files.a).unwrap()
        }));
        // The file that was read stays as it is in the next two cases.
        assert_changed(read_a_during(|files| {
            files.move_a_away();
            fs::rename(files.root.join("b"), files.root.join("a")).unwrap();
        }));
        assert_changed(read_a_during(|files| {
            symlink(files.move_a_away(), files.root.join("a")).unwrap();
        }));
        let removed = read_a_during(|files| fs::remove_file(&files.a).unwrap());
        assert!(matches!(removed, Err(LoadProblem::Read(_))));
    }

    #[test]
    fn a_resolved_path_that_becomes_a_link_is_refused() {
        let link_a_to = |files: &Files, target: &Path| {
            fs::remove_file(&files.a).unwrap();
            symlink(target, &files.a).unwrap();
        };
        assert_changed(read_a_after(|files| link_a_to(files, &files.b)));
        assert_changed(read_a_after(|files| link_a_to(files, &files.root)));
        assert_changed(read_a_after(|files| {
            files.move_a_away();
            symlink(files.root.join("b"), files.root.join("a")).unwrap();
        }));
    }

    #[test]
    fn a_recording_directory_stays_at_a_base_that_becomes_a_link() {
        let files = Files::new();
        let base = files.root.join("a");
        files.move_a_away();
        symlink(files.root.join("b"), &base).unwrap();
        let real = |written: &Path| real_path(&base, written).unwrap();
        assert_eq!(real(Path::new("data/new")), base.join("data/new"));
        assert_eq!(real(Path::new("../data")), files.root.join("data"));
        // A link in the written path itself is followed.
        assert_eq!(real(&base.join("data")), files.root.join("b/data"));
    }
}
