//! Reading session files from disk.

use std::{
    ffi::OsStr,
    fs,
    io::ErrorKind,
    os::unix::{ffi::OsStrExt as _, fs::symlink},
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc,
    thread,
    time::Duration,
};

use cam_recorder_config::{LoadError, LoadProblem, LoadedSession, MAX_DOCUMENT_BYTES, load};
use tempfile::TempDir;

const TWO_CAMERAS: &str = include_str!("data/two-cameras.toml");

struct Workspace {
    _directory: TempDir,
    root: PathBuf,
}

impl Workspace {
    fn new() -> Self {
        let directory = TempDir::new().unwrap();
        let root = fs::canonicalize(directory.path()).unwrap();
        Self {
            _directory: directory,
            root,
        }
    }

    fn write(&self, name: &str, recording_directory: &str) -> PathBuf {
        let path = self.root.join(name);
        let content = TWO_CAMERAS.replace("/srv/session/recordings", recording_directory);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        path
    }

    fn entries(&self) -> usize {
        fs::read_dir(&self.root).unwrap().count()
    }
}

fn directory(loaded: &LoadedSession) -> &Path {
    loaded.session.directory()
}

#[test]
fn a_relative_directory_starts_at_the_real_session_file() {
    let workspace = Workspace::new();
    let file = workspace.write("sessions/today.toml", "../data/new");
    let link = workspace.root.join("current.toml");
    symlink(&file, &link).unwrap();

    let loaded = load(&link).unwrap();
    assert_eq!(loaded.path, file);
    assert_eq!(loaded.source, fs::read(&file).unwrap());
    assert_eq!(directory(&loaded), workspace.root.join("data/new"));
    assert!(!workspace.root.join("data").exists(), "nothing is created");
}

#[test]
fn links_in_the_directory_are_followed_before_going_up() {
    let workspace = Workspace::new();
    fs::create_dir_all(workspace.root.join("disk/deep")).unwrap();
    symlink("disk/deep", workspace.root.join("target")).unwrap();
    symlink(
        workspace.root.join("target"),
        workspace.root.join("absolute"),
    )
    .unwrap();

    for (written, real) in [
        ("target/run", "disk/deep/run"),
        ("target/../run", "disk/run"),
        ("absolute/../run", "disk/run"),
        ("missing/../run", "run"),
        ("./.", ""),
    ] {
        let loaded = load(&workspace.write("session.toml", written)).unwrap();
        assert_eq!(
            directory(&loaded),
            workspace.root.join(real).components().as_path(),
            "{written}"
        );
    }
    // The hash covers the real path, whichever way it is written.
    let through_link = load(&workspace.write("a.toml", "target/run")).unwrap();
    let direct = load(&workspace.write("b.toml", "disk/deep/run")).unwrap();
    assert_eq!(through_link.session.sha256(), direct.session.sha256());
}

#[test]
fn a_directory_that_the_system_cannot_reach_is_refused() {
    let workspace = Workspace::new();
    fs::write(workspace.root.join("notes"), "text").unwrap();
    symlink("circle", workspace.root.join("circle")).unwrap();
    for written in ["notes/../run", "notes/..", "circle/run"] {
        let error = load(&workspace.write("session.toml", written)).unwrap_err();
        let LoadProblem::Config(problem) = &error.problem else {
            panic!("{written}: {error}");
        };
        assert_eq!(problem.field(), "recording.directory");
    }
}

#[test]
fn errors_name_the_file_and_the_key() {
    let workspace = Workspace::new();
    let missing = workspace.root.join("missing.toml");
    let error = load(&missing).unwrap_err();
    assert!(matches!(error.problem, LoadProblem::Read(_)));
    assert!(error.to_string().starts_with(missing.to_str().unwrap()));

    let file = workspace.write("session.toml", "~/recordings");
    let entries = workspace.entries();
    let message = load(&file).unwrap_err().to_string();
    let expected = format!("{}: recording.directory must not", file.display());
    assert!(message.starts_with(&expected), "{message}");
    assert_eq!(workspace.entries(), entries, "no directory named ~");
}

#[test]
fn an_oversized_file_is_refused_with_its_size() {
    let workspace = Workspace::new();
    let file = workspace.root.join("large.toml");
    fs::write(&file, vec![b'#'; MAX_DOCUMENT_BYTES + 700]).unwrap();
    let error = load(&file).unwrap_err();
    let LoadProblem::Config(problem) = &error.problem else {
        panic!("{error}");
    };
    assert_eq!(
        problem.diagnostic_json().as_deref(),
        Some(r#"{"field":"configuration","actual":4195004,"unit":"bytes","maximum":4194304}"#)
    );
}

fn refused_before_reading(error: &LoadError) -> bool {
    matches!(&error.problem, LoadProblem::Read(error) if error.kind() == ErrorKind::InvalidInput)
}

#[test]
fn only_regular_files_are_read() {
    let workspace = Workspace::new();
    let fifo = workspace.root.join("fifo");
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    for path in [fifo, workspace.root.clone(), PathBuf::from("/dev/zero")] {
        // A thread, because a wrong implementation would wait here forever.
        let (sender, receiver) = mpsc::channel();
        let opened = path.clone();
        thread::spawn(move || sender.send(load(&opened)).unwrap());
        let error = receiver
            .recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|_| panic!("{} blocks", path.display()))
            .unwrap_err();
        assert!(refused_before_reading(&error), "{error}");
    }
}

#[test]
fn a_path_that_is_not_utf8_is_refused() {
    let workspace = Workspace::new();
    let file = workspace.write("session.toml", "data");
    let unreadable = workspace.root.join(OsStr::from_bytes(b"session-\xff.toml"));
    fs::rename(file, &unreadable).unwrap();
    let link = workspace.root.join("link.toml");
    symlink(&unreadable, &link).unwrap();
    for path in [unreadable, link] {
        assert!(refused_before_reading(&load(&path).unwrap_err()));
    }
}

#[test]
fn an_error_chain_shows_each_message_once() {
    let workspace = Workspace::new();
    let file = workspace.write("session.toml", "~/recordings");
    for path in [file, workspace.root.join("missing.toml")] {
        let error = load(&path).unwrap_err();
        assert!(std::error::Error::source(&error).is_none(), "{error}");
    }
}
