//! What an operator can point the recorder at.

use std::{
    env, fs,
    os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, UNIX_EPOCH},
};

use cam_recorder_config::FilenameTemplate;
use cam_recorder_output::{OutputError, RunDirectory, check_output};
use rustix::{
    fs::Mode,
    process::{geteuid, umask},
};
use tempfile::TempDir;

fn directory() -> (TempDir, PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(directory.path()).unwrap();
    (directory, root)
}

/// The error of `check` and of `record`, which must agree.
fn refusal(recordings: &Path) -> String {
    let checked = check_output(recordings).unwrap_err();
    let created = RunDirectory::create(recordings, UNIX_EPOCH).err().unwrap();
    assert_eq!(checked.to_string(), created.to_string());
    checked.to_string()
}

fn assert_empty(directory: &Path) {
    assert_eq!(fs::read_dir(directory).unwrap().count(), 0);
}

#[test]
fn a_run_has_a_directory_named_after_its_start() {
    let (_guard, root) = directory();
    let recordings = root.join("new/recordings");
    let start = UNIX_EPOCH + Duration::new(1_798_675_200, 7_000);
    let run = RunDirectory::create(&recordings, start).unwrap();
    assert_eq!(
        run.path(),
        recordings.join("record-20261231T000000.000007Z")
    );
    assert_empty(run.path());

    let error = RunDirectory::create(&recordings, start).err().unwrap();
    assert!(matches!(error, OutputError::Run { retained, .. } if retained.is_empty()));
    assert!(run.path().is_dir());
    assert_eq!(fs::read_dir(&recordings).unwrap().count(), 1);
}

#[test]
fn a_link_in_the_path_is_refused_wherever_it_leads() {
    let (_guard, root) = directory();
    let target = root.join("target");
    fs::create_dir(&target).unwrap();
    symlink(&target, root.join("link")).unwrap();
    symlink(root.join("missing"), root.join("dangling")).unwrap();
    for (path, link) in [
        ("link", "link"),
        ("link/recordings", "link"),
        ("dangling", "dangling"),
    ] {
        assert_eq!(
            refusal(&root.join(path)),
            format!(
                "Cannot access recording directory {}: {} is a symbolic link that was not \
                 there before",
                root.join(path).display(),
                root.join(link).display()
            )
        );
    }
    assert_empty(&target);
    assert!(!root.join("missing").exists());
}

#[test]
fn unusable_paths_are_refused_without_creating_anything() {
    let (_guard, root) = directory();
    let file = root.join("file");
    fs::write(&file, "content").unwrap();
    assert!(refusal(&file.join("recordings")).ends_with("file is not a directory"));
    refusal(&root.join("new").join("n".repeat(256)));
    refusal(&root.join("new/../recordings"));
    refusal(Path::new("recordings"));
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
    assert_eq!(fs::read(&file).unwrap(), b"content");
}

/// Linux gives no path that is longer than a page.
#[test]
fn a_path_too_long_for_the_files_of_a_run_is_refused() {
    let (_guard, root) = directory();
    let path_of_length = |length: usize| {
        let mut path = root.clone();
        while length - path.as_os_str().len() > 256 {
            path.push("n".repeat(200));
        }
        path.push("n".repeat(length - path.as_os_str().len() - 1));
        path
    };
    for length in [3809, 4090] {
        assert!(refusal(&path_of_length(length)).contains("File name too long"));
    }
    assert_empty(&root);

    let recordings = path_of_length(3808);
    check_output(&recordings).unwrap();
    let mut run = RunDirectory::create(&recordings, UNIX_EPOCH).unwrap();
    // The longest name that a segment can have.
    let segment = run
        .reserve(&"s".repeat(FilenameTemplate::MAX_STEM_BYTES))
        .unwrap()
        .create()
        .unwrap();
    segment.keep_incomplete().unwrap();
}

#[test]
fn a_read_only_directory_is_refused() {
    if geteuid().is_root() {
        return;
    }
    let (_guard, root) = directory();
    let set_mode = |mode| fs::set_permissions(&root, fs::Permissions::from_mode(mode)).unwrap();
    set_mode(0o555);
    for path in [root.clone(), root.join("recordings")] {
        let expected = format!("Cannot create a session in {}: ", root.display());
        assert!(refusal(&path).starts_with(&expected));
    }
    set_mode(0o755);
    assert_empty(&root);
}

/// The umask belongs to the whole process, so each value needs its own.
#[test]
fn rights_follow_the_umask_of_the_operator() {
    const MASK: &str = "CAM_RECORDER_TEST_UMASK";
    if let Ok(mask) = env::var(MASK) {
        let (_guard, root) = directory();
        let mask = u32::from_str_radix(&mask, 8).unwrap();
        umask(Mode::from_raw_mode(mask));
        let created = RunDirectory::create(&root.join("recordings"), UNIX_EPOCH);
        if mask == 0o777 {
            // Nobody can open what this umask creates.
            assert!(created.is_err());
            return;
        }
        let mut run = created.unwrap();
        let log = run.create_log().unwrap();
        let segment = run.reserve("s").unwrap().create().unwrap();
        let mode = |metadata: fs::Metadata| metadata.mode() & 0o777;
        for path in [root.join("recordings"), run.path().to_owned()] {
            assert_eq!(mode(fs::metadata(path).unwrap()), 0o777 & !mask);
        }
        for file in [&log, segment.file()] {
            assert_eq!(mode(file.metadata().unwrap()), 0o666 & !mask);
        }
        return;
    }
    for mask in ["0002", "0022", "0077", "0777"] {
        let status = Command::new(env::current_exe().unwrap())
            .args(["--exact", "rights_follow_the_umask_of_the_operator"])
            .env(MASK, mask)
            .status()
            .unwrap();
        assert!(status.success(), "umask {mask}");
    }
}
