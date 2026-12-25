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
        .and_then(|()| read_unchanged(&resolved))
        .map_err(|problem| fail(&resolved, problem))?;
    let session = DeclaredSession::parse(&source)
        .and_then(|declared| {
            let base = resolved.parent().unwrap_or(Path::new("/"));
            let directory = real_path(&base.join(declared.directory()))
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
    /// Another program wrote the file at the same time.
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

fn read_unchanged(path: &Path) -> Result<Vec<u8>, LoadProblem> {
    let mut file = OpenedFile::open(path)?;
    let content = file.content()?;
    file.check_unchanged()?;
    Ok(content)
}

/// A file with the state it had before anything was read from it.
struct OpenedFile<'a> {
    path: &'a Path,
    file: File,
    before: Metadata,
}

impl<'a> OpenedFile<'a> {
    fn open(path: &'a Path) -> io::Result<Self> {
        // The kind is checked on the opened file, so that nothing can take its
        // place in between. Without O_NONBLOCK, opening a FIFO waits for a
        // writer, and without O_NOCTTY a terminal could take over the process.
        let file = File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(path)?;
        let before = file.metadata()?;
        if !before.is_file() {
            return Err(invalid_input("not a regular file"));
        }
        Ok(Self { path, file, before })
    }

    fn content(&mut self) -> Result<Vec<u8>, LoadProblem> {
        let mut content = Vec::new();
        (&mut self.file)
            .take(MAX_DOCUMENT_BYTES as u64 + 1)
            .read_to_end(&mut content)?;
        if content.len() > MAX_DOCUMENT_BYTES {
            let size = usize::try_from(self.before.len()).unwrap_or(usize::MAX);
            parse::check_size(size.max(content.len()))?;
        }
        Ok(content)
    }

    fn check_unchanged(&self) -> Result<(), LoadProblem> {
        let before = version(&self.before);
        // The name may meanwhile belong to a new file that replaced this one.
        let named = fs::metadata(self.path)?;
        if version(&self.file.metadata()?) == before && version(&named) == before {
            Ok(())
        } else {
            Err(LoadProblem::Changed)
        }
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
                // What cannot be inspected is reported when it is opened.
                if fs::symlink_metadata(&resolved).is_ok_and(|found| found.is_symlink()) {
                    links += 1;
                    if links > MAX_SYMLINKS {
                        return Err(io::Error::other("too many levels of symbolic links"));
                    }
                    let target = fs::read_link(&resolved)?;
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
    use std::time::{Duration, SystemTime};

    /// What a reader notices if `change` happens to a file with the content
    /// `old` between reading and the final check.
    fn read_during(change: impl FnOnce(&Path)) -> Result<(), LoadProblem> {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.toml");
        fs::write(&path, "old").unwrap();
        let mut file = OpenedFile::open(&path).unwrap();
        assert_eq!(file.content().unwrap(), b"old");
        change(&path);
        file.check_unchanged()
    }

    #[test]
    fn a_file_that_changes_while_it_is_read_is_refused() {
        read_during(|_| {}).unwrap();

        let longer = read_during(|path| fs::write(path, "newer").unwrap());
        assert!(matches!(longer, Err(LoadProblem::Changed)));

        let same_size = read_during(|path| {
            fs::write(path, "new").unwrap();
            let later = SystemTime::now() + Duration::from_secs(5);
            let file = File::options().write(true).open(path).unwrap();
            file.set_modified(later).unwrap();
        });
        assert!(matches!(same_size, Err(LoadProblem::Changed)));

        let replaced = read_during(|path| {
            let other = path.with_extension("new");
            fs::write(&other, "old").unwrap();
            fs::rename(other, path).unwrap();
        });
        assert!(matches!(replaced, Err(LoadProblem::Changed)));

        let removed = read_during(|path| fs::remove_file(path).unwrap());
        assert!(matches!(removed, Err(LoadProblem::Read(_))));
    }
}
