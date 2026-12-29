//! Names, files and the end of a run.

use std::{
    collections::BTreeSet,
    fs::{self, File, Permissions},
    io::{Read as _, Write as _},
    os::unix::fs::{PermissionsExt as _, symlink},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use cam_recorder_output::{
    DataLocation, KeptReason, NameState, PublishError, PublishStep, Removal, ReserveError,
    RunDirectory, SegmentFile,
};
use rustix::process::geteuid;
use sha2::{Digest as _, Sha256};
use tempfile::TempDir;

const LOG: &[u8] = b"{\"event\":\"session-start\"}\n";
const TOML: &str = "schema_version = 2\n";

fn new_run() -> (TempDir, RunDirectory) {
    let directory = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(directory.path()).unwrap();
    (directory, RunDirectory::create(&root, UNIX_EPOCH).unwrap())
}

fn names(directory: &Path) -> BTreeSet<String> {
    fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect()
}

fn set<const N: usize>(names: [&str; N]) -> BTreeSet<String> {
    names.map(str::to_owned).into()
}

fn write_segment(run: &mut RunDirectory, stem: &str, content: &[u8]) -> SegmentFile {
    let segment = run.reserve(stem).unwrap().create().unwrap();
    segment.file().write_all(content).unwrap();
    segment
}

/// The path that the error gives for the data.
fn data(error: &PublishError) -> &Path {
    match &error.state.data {
        DataLocation::At(path) => path,
        _ => panic!("no path to the data: {error}"),
    }
}

/// The name that a segment called `stem` gets.
fn reserved(run: &mut RunDirectory, stem: &str) -> String {
    let path = run.reserve(stem).unwrap().path();
    assert_eq!(path.parent().unwrap(), run.path());
    path.file_name().unwrap().to_str().unwrap().to_owned()
}

#[test]
fn equal_names_get_separate_files() {
    let (_guard, mut run) = new_run();
    let first = write_segment(&mut run, "same", b"first");
    let second = write_segment(&mut run, "same", b"second");
    // They may finish in another order.
    second.publish().unwrap();
    first.publish().unwrap();
    assert_eq!(names(run.path()), set(["same.h5", "same-001.h5"]));
    assert_eq!(fs::read(run.path().join("same.h5")).unwrap(), b"first");
    assert_eq!(fs::read(run.path().join("same-001.h5")).unwrap(), b"second");
}

#[test]
fn names_that_differ_only_in_case_are_equal() {
    let (_guard, mut run) = new_run();
    assert_eq!(reserved(&mut run, "Mouse-Σ"), "Mouse-Σ.h5");
    assert_eq!(reserved(&mut run, "mouse-ς"), "mouse-ς-001.h5");
    assert_eq!(reserved(&mut run, "MOUSE-σ"), "MOUSE-σ-002.h5");
    fs::write(run.path().join("RAT.H5"), "").unwrap();
    assert_eq!(reserved(&mut run, "rat"), "rat-001.h5");
}

#[test]
fn reservations_see_changed_names_in_the_original_directory() {
    let (_guard, mut run) = new_run();
    let first = run.reserve("clip").unwrap();
    run.release(first);

    let moved = run.path().with_file_name("moved");
    fs::rename(run.path(), &moved).unwrap();
    fs::create_dir(run.path()).unwrap();
    fs::write(run.path().join("CLIP-002.H5"), "").unwrap();
    fs::write(moved.join("CLIP.H5"), "").unwrap();
    fs::write(moved.join("Clip-001.Incomplete.H5"), "").unwrap();
    assert_eq!(reserved(&mut run, "clip"), "clip-002.h5");

    fs::rename(moved.join("CLIP.H5"), moved.join("other.h5")).unwrap();
    assert_eq!(reserved(&mut run, "clip"), "clip.h5");
}

#[test]
fn every_kind_of_existing_entry_takes_a_name() {
    let (_guard, mut run) = new_run();
    let path = run.path().to_owned();
    fs::write(path.join("finished.h5"), "").unwrap();
    fs::write(path.join("unfinished.incomplete.h5"), "").unwrap();
    symlink("nowhere", path.join("dangling.h5")).unwrap();
    fs::create_dir(path.join("directory.h5")).unwrap();
    fs::write(path.join("twice.h5"), "").unwrap();
    fs::write(path.join("twice-001.incomplete.h5"), "").unwrap();
    for (stem, expected) in [
        ("finished", "finished-001.h5"),
        ("unfinished", "unfinished-001.h5"),
        ("dangling", "dangling-001.h5"),
        ("directory", "directory-001.h5"),
        ("twice", "twice-002.h5"),
        ("free", "free.h5"),
    ] {
        assert_eq!(reserved(&mut run, stem), expected);
    }
}

#[test]
fn a_request_without_a_free_name_is_refused() {
    let (_guard, mut run) = new_run();
    let given: BTreeSet<String> = (0..1000).map(|_| reserved(&mut run, "s")).collect();
    assert_eq!(given.len(), 1000);
    assert!(given.contains("s-999.h5"));
    let error = run.reserve("s").err().unwrap();
    assert!(matches!(error, ReserveError::Exhausted));
    assert_eq!(
        error.to_string(),
        "recording filename collision attempts exhausted"
    );
}

#[test]
fn a_rejected_request_gives_its_name_back() {
    let (_guard, mut run) = new_run();
    let rejected = run.reserve("s").unwrap();
    run.release(rejected);
    drop(run.reserve("s").unwrap());
    // Dropping the names of an accepted segment does not free them.
    assert_eq!(reserved(&mut run, "s"), "s-001.h5");
}

#[test]
fn a_reservation_only_frees_names_of_its_own_run() {
    let ((_guard, mut run), (_other_guard, mut other)) = (new_run(), new_run());
    let live = run.reserve("s").unwrap();
    run.release(other.reserve("s").unwrap());
    assert_eq!(reserved(&mut run, "s"), "s-001.h5");
    assert_eq!(reserved(&mut other, "s"), "s-001.h5");
    live.create().unwrap().publish().unwrap();
}

#[test]
fn stems_cannot_leave_the_directory_or_look_unfinished() {
    let (_guard, mut run) = new_run();
    let too_long = "n".repeat(238);
    for stem in [
        "",
        "../s",
        "/s",
        "a/b",
        "nul\0",
        "s.incomplete",
        "S.Incomplete",
        &too_long,
    ] {
        assert!(
            matches!(run.reserve(stem), Err(ReserveError::Unusable(_))),
            "{stem:?}"
        );
    }
    // The longest name still has room for a suffix.
    let longest = &too_long[1..];
    drop(run.reserve(longest).unwrap());
    write_segment(&mut run, longest, b"").publish().unwrap();
}

#[test]
fn a_name_is_only_given_if_its_file_can_be_created() {
    let refusal = |run: &mut RunDirectory| {
        let error = run.reserve("s").err().unwrap();
        assert!(matches!(error, ReserveError::Unavailable { .. }), "{error}");
        let path = run.path().join("s.h5");
        let text = error.to_string();
        let start = format!("cannot create the recording {}: ", path.display());
        assert!(text.starts_with(&start), "{text}");
        text
    };
    let (_guard, mut run) = new_run();
    fs::remove_dir(run.path()).unwrap();
    assert!(refusal(&mut run).ends_with("the directory was deleted"));
    // Another directory at the same path does not help, because the run does
    // not write into it.
    fs::create_dir(run.path()).unwrap();
    refusal(&mut run);

    if geteuid().is_root() {
        return;
    }
    let (_guard, mut run) = new_run();
    let set_mode = |mode| fs::set_permissions(run.path(), Permissions::from_mode(mode)).unwrap();
    set_mode(0o555);
    refusal(&mut run);
    let path = run.path().to_owned();
    fs::set_permissions(path, Permissions::from_mode(0o755)).unwrap();
    // The refused name is still free.
    assert_eq!(reserved(&mut run, "s"), "s.h5");
}

#[test]
fn a_file_that_appears_after_the_reservation_stays() {
    for name in ["s.h5", "s.incomplete.h5"] {
        let (_guard, mut run) = new_run();
        let segment = run.reserve("s").unwrap();
        fs::write(run.path().join(name), "foreign").unwrap();
        let error = segment.create().unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "recording artifact already exists for {}",
                run.path().join("s.h5").display()
            )
        );
        assert_eq!(names(run.path()), set([name]));
        assert_eq!(fs::read(run.path().join(name)).unwrap(), b"foreign");
    }
}

#[test]
fn a_target_that_appears_while_writing_is_never_replaced() {
    let (_guard, mut run) = new_run();
    let segment = write_segment(&mut run, "s", b"recording");
    fs::write(run.path().join("s.h5"), "foreign").unwrap();
    let error = segment.publish().unwrap_err();
    assert_eq!(error.step, PublishStep::Link);
    assert_eq!(
        (error.state.final_name, error.state.temporary_name),
        (NameState::OtherFile, NameState::ThisFile)
    );
    assert_eq!(fs::read(run.path().join("s.h5")).unwrap(), b"foreign");
    assert_eq!(fs::read(data(&error)).unwrap(), b"recording");
    assert_eq!(
        error.to_string(),
        format!(
            "the recording is complete but does not have its final name {}: File exists (os \
             error 17). Its data is in {}",
            run.path().join("s.h5").display(),
            run.path().join("s.incomplete.h5").display()
        )
    );
    assert!(error.into_unpublished().is_none());
}

#[test]
fn a_replaced_or_linked_temporary_file_is_not_published() {
    let (_guard, mut run) = new_run();
    let path = run.path().to_owned();

    let segment = write_segment(&mut run, "moved", b"recording");
    fs::rename(segment.incomplete_path(), path.join("aside")).unwrap();
    fs::write(segment.incomplete_path(), "foreign").unwrap();
    let error = segment.publish().unwrap_err();
    assert_eq!(error.step, PublishStep::CheckTemporaryName);
    assert_eq!(
        (error.state.final_name, error.state.temporary_name),
        (NameState::Missing, NameState::OtherFile)
    );
    assert_eq!(data(&error), path.join("aside"));
    let foreign = path.join("moved.incomplete.h5");
    assert_eq!(fs::read(foreign).unwrap(), b"foreign");

    let segment = write_segment(&mut run, "linked", b"recording");
    fs::hard_link(segment.incomplete_path(), path.join("second")).unwrap();
    let error = segment.publish().unwrap_err();
    assert_eq!(error.step, PublishStep::CheckTemporaryName);
    assert_eq!(error.state.temporary_name, NameState::ThisFile);

    let segment = write_segment(&mut run, "deleted", b"recording");
    fs::remove_file(segment.incomplete_path()).unwrap();
    let error = segment.publish().unwrap_err();
    assert_eq!(
        (error.state.final_name, error.state.temporary_name),
        (NameState::Missing, NameState::Missing)
    );
    assert_eq!(error.state.data, DataLocation::Lost);
    let mut content = Vec::new();
    let segment = error.into_unpublished().unwrap();
    File::open(segment.library_path())
        .unwrap()
        .read_to_end(&mut content)
        .unwrap();
    assert_eq!(content, b"recording", "the open file still has the data");
}

#[test]
fn a_moved_run_directory_keeps_its_files_together_and_is_reported() {
    let (_guard, mut run) = new_run();
    run.check_location().unwrap();
    let segment = write_segment(&mut run, "s", b"recording");
    let moved = run.path().with_file_name("moved");
    fs::rename(run.path(), &moved).unwrap();
    assert!(run.check_location().is_err());
    fs::create_dir(run.path()).unwrap();
    assert!(run.check_location().is_err());

    assert_eq!(segment.publish().unwrap(), moved.join("s.h5"));
    run.create_log().unwrap();
    for (revision, name) in [
        (0, "effective-session.toml"),
        (1, "effective-session-0001.toml"),
    ] {
        let saved = run.save_settings(revision, TOML).unwrap();
        assert_eq!(saved.path, moved.join(name));
        fs::remove_file(saved.path).unwrap();
    }
    assert_eq!(names(&moved), set(["runtime.jsonl", "s.h5"]));
    assert_eq!(names(run.path()), set([]));
    let error = run.check_location().unwrap_err();
    assert!(error.to_string().starts_with(&format!(
        "Run directory moved or replaced, or no longer accessible at {}.",
        run.path().display()
    )));
    let place = format!("Its files are in {}.", moved.display());
    assert!(error.to_string().contains(&place), "{error}");
}

/// Repeats the system calls of the HDF5 C library for a new file and for
/// reading it back. It opens the path, finds the real path of a link and
/// requires that both are the same file.
#[test]
fn a_library_can_create_and_read_the_file_through_its_path() {
    let (_guard, mut run) = new_run();
    let segment = run.reserve("s").unwrap().create().unwrap();
    let path: PathBuf = segment.library_path().to_owned();
    let mut created = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)
        .unwrap();
    assert!(fs::symlink_metadata(&path).unwrap().is_symlink());
    assert_eq!(fs::canonicalize(&path).unwrap(), segment.incomplete_path());
    created.write_all(b"written by a library").unwrap();
    drop(created);

    // A foreign file under the temporary name is neither read nor changed.
    let aside = run.path().join("aside");
    fs::rename(segment.incomplete_path(), &aside).unwrap();
    fs::write(segment.incomplete_path(), "foreign").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"written by a library");
    assert_eq!(fs::canonicalize(&path).unwrap(), aside);
    assert_eq!(fs::read(segment.incomplete_path()).unwrap(), b"foreign");
    fs::rename(aside, segment.incomplete_path()).unwrap();

    let published = segment.publish().unwrap();
    assert_eq!(fs::read(published).unwrap(), b"written by a library");
}

#[test]
fn settings_of_a_taken_revision_get_the_next_free_one() {
    let (_guard, mut run) = new_run();
    let first = run.save_settings(0, TOML).unwrap();
    assert_eq!(first.path, run.path().join("effective-session.toml"));
    assert!(run.save_settings(0, "changed").is_err());
    assert_eq!(fs::read_to_string(&first.path).unwrap(), TOML);

    fs::write(run.path().join("effective-session-0002.toml"), "foreign").unwrap();
    let revisions: Vec<u32> = [1, 2, 4]
        .map(|revision| run.save_settings(revision, TOML).unwrap().revision)
        .into();
    assert_eq!(revisions, [1, 3, 4]);
    let foreign = run.path().join("effective-session-0002.toml");
    assert_eq!(fs::read_to_string(foreign).unwrap(), "foreign");
}

/// A run with a log and settings, and the hash of the log.
fn unused_run() -> (TempDir, RunDirectory, [u8; 32]) {
    let (guard, mut run) = new_run();
    run.create_log().unwrap().write_all(LOG).unwrap();
    run.save_settings(0, TOML).unwrap();
    (guard, run, Sha256::digest(LOG).into())
}

#[test]
fn retained_files_must_match_both_the_original_handles_and_the_written_bytes() {
    for (name, bytes) in [
        ("runtime.jsonl", LOG),
        ("effective-session.toml", TOML.as_bytes()),
    ] {
        for replace in [true, false] {
            let (_guard, run, log) = unused_run();
            let path = run.path().join(name);
            let mut contents = bytes.to_owned();
            if replace {
                fs::rename(&path, run.path().join("original")).unwrap();
            } else {
                contents[0] = b'!';
            }
            fs::write(&path, &contents).unwrap();
            assert!(matches!(
                run.check_session_files(log),
                Err(KeptReason::FileChanged(changed)) if changed == name
            ));
            assert_eq!(fs::read(path).unwrap(), contents);
        }
    }
}

#[test]
fn an_unused_run_directory_is_removed_and_the_recording_directory_stays() {
    let (guard, run, log) = unused_run();
    assert!(matches!(run.remove_unused(Some(log)), Ok(Removal::Removed)));
    assert_eq!(names(guard.path()), set([]));

    let (guard, run) = new_run();
    assert!(matches!(run.remove_unused(None), Ok(Removal::Removed)));
    assert_eq!(names(guard.path()), set([]));
}

#[test]
fn anything_unexpected_keeps_the_whole_run_directory() {
    type Change = fn(&Path);
    let changes: [(&str, Change); 9] = [
        ("foreign file", |run| {
            fs::write(run.join("notes"), "").unwrap()
        }),
        ("foreign directory", |run| {
            fs::create_dir(run.join("d")).unwrap()
        }),
        ("recording", |run| {
            fs::write(run.join("s.incomplete.h5"), "").unwrap();
        }),
        ("longer log", |run| {
            let mut log = File::options()
                .append(true)
                .open(run.join("runtime.jsonl"))
                .unwrap();
            log.write_all(b"note").unwrap();
        }),
        ("edited settings of equal size", |run| {
            let edited = TOML.replace('2', "3");
            fs::write(run.join("effective-session.toml"), edited).unwrap();
        }),
        ("replaced log", |run| {
            fs::remove_file(run.join("runtime.jsonl")).unwrap();
            fs::write(run.join("runtime.jsonl"), LOG).unwrap();
        }),
        ("linked log", |run| {
            fs::hard_link(run.join("runtime.jsonl"), run.with_extension("link")).unwrap();
        }),
        ("missing settings", |run| {
            fs::remove_file(run.join("effective-session.toml")).unwrap();
        }),
        ("moved directory", |run| {
            fs::rename(run, run.with_extension("moved")).unwrap();
            symlink(run.with_extension("moved"), run).unwrap();
        }),
    ];
    for (what, change) in changes {
        let (guard, run, log) = unused_run();
        change(run.path());
        let path = run.path().to_owned();
        let before = (names(guard.path()), names(&path));
        let removal = run.remove_unused(Some(log)).unwrap();
        assert!(matches!(removal, Removal::Kept(_)), "{what}");
        assert_eq!((names(guard.path()), names(&path)), before, "{what}");
    }
    let (_guard, run, _) = unused_run();
    let removal = run.remove_unused(None).unwrap();
    assert!(matches!(
        removal,
        Removal::Kept(KeptReason::FileChanged("runtime.jsonl"))
    ));
}
