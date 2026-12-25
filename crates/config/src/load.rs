//! Reading a session file and finding its recording directory.

use std::{
    error::Error,
    ffi::OsString,
    fmt, fs,
    fs::{File, Metadata},
    io,
    io::Read as _,
    os::unix::fs::MetadataExt as _,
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

/// Reads the session file at `path`.
///
/// Besides the file this looks at the symbolic links in `path` and in the
/// recording directory, because the hash of a session covers the real path. The
/// recording directory need not exist, and nothing is created.
pub fn load(path: &Path) -> Result<LoadedSession, LoadError> {
    let fail = |path: &Path, problem| LoadError {
        path: path.to_owned(),
        problem,
    };
    let resolved = fs::canonicalize(path).map_err(|error| fail(path, error.into()))?;
    let source = read_unchanged(&resolved).map_err(|problem| fail(&resolved, problem))?;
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
        match &self.problem {
            LoadProblem::Read(error) => error.source(),
            LoadProblem::Changed => None,
            LoadProblem::Config(error) => error.source(),
        }
    }
}

fn read_unchanged(path: &Path) -> Result<Vec<u8>, LoadProblem> {
    let mut file = File::open(path)?;
    let before = file.metadata()?;
    let mut content = Vec::new();
    file.by_ref()
        .take(MAX_DOCUMENT_BYTES as u64 + 1)
        .read_to_end(&mut content)?;
    if content.len() > MAX_DOCUMENT_BYTES {
        let size = usize::try_from(before.len()).unwrap_or(usize::MAX);
        parse::check_size(size.max(content.len()))?;
    }
    let after = file.metadata()?;
    // The name may meanwhile belong to a new file that replaced this one.
    let named = fs::metadata(path)?;
    if version(&before) == version(&after) && version(&after) == version(&named) {
        Ok(content)
    } else {
        Err(LoadProblem::Changed)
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
