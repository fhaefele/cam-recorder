//! Other programs that change the names of a recording.

use std::{
    fs::{self, Permissions},
    os::unix::fs::PermissionsExt as _,
    sync::atomic::AtomicBool,
};

use rustix::{fs::OFlags, io::Errno, process::geteuid};

use super::*;
use crate::{
    Durability, NameState, PublishStep, Published, Removal,
    directory::{Directory, NotRemoved, handle_path, on_same_device, open_gate},
    probe::check_with,
    staged::{Goal, Staged},
};

const FOREIGN: &[u8] = b"another file";
const LINKED: (Step, &str) = (Step::Link, "s.h5");
const REMOVED: (Step, &str) = (Step::RemoveFile, "s.incomplete.h5");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Change {
    Replace,
    Delete,
    Move,
}

/// Changes the final name of the recording. `moved` is where it may go.
fn change_final_name(scene: &Scene, change: Change) -> impl Fn() + Send + Sync + 'static {
    let (published, foreign) = (scene.run().join("s.h5"), scene.root().join("foreign"));
    let moved = moved(scene);
    fs::write(&foreign, FOREIGN).unwrap();
    move || match change {
        Change::Replace => fs::rename(&foreign, &published).unwrap(),
        Change::Delete => fs::remove_file(&published).unwrap(),
        Change::Move => fs::rename(&published, &moved).unwrap(),
    }
}

fn moved(scene: &Scene) -> PathBuf {
    scene.root().join("collected.h5")
}

fn incomplete(scene: &Scene) -> PathBuf {
    scene.run().join("s.incomplete.h5")
}

#[track_caller]
fn assert_published(error: &PublishError, scene: &Scene) {
    let text = error.to_string();
    let path = scene.run().join("s.h5");
    assert_eq!(error.state.published, Published::Yes, "{text}");
    assert!(
        text.starts_with(&format!("recording published to {}, but ", path.display())),
        "{text}"
    );
}

#[track_caller]
fn assert_names_data(error: &PublishError, path: &Path) {
    assert_eq!(data(error), path, "{error}");
    assert_eq!(fs::read(path).unwrap(), FINISHED, "{error}");
    let text = error.to_string();
    assert!(
        text.contains(&format!("Its data is in {}", path.display())),
        "{text}"
    );
}

#[test]
fn the_temporary_name_stays_if_the_final_one_leads_elsewhere() {
    for change in [Change::Replace, Change::Delete, Change::Move] {
        for before in [Step::SyncDirectory, Step::RemoveFile] {
            let scene = Scene::new();
            let changed = change_final_name(&scene, change);
            let gate = gate_after(LINKED, before, move || {
                changed();
                Ok(())
            });
            let error = segment(&scene, &gate).publish().unwrap_err();
            assert_eq!(error.step, PublishStep::CheckFinalName);
            assert_published(&error, &scene);
            assert_names_data(&error, &incomplete(&scene));
            // An operator must not take the last name for a leftover.
            let text = error.to_string();
            assert!(text.contains("was kept on purpose"), "{text}");
            if change == Change::Replace {
                assert_eq!(error.state.final_name, NameState::OtherFile);
                assert_eq!(fs::read(scene.run().join("s.h5")).unwrap(), FOREIGN);
            }
            assert!(error.into_unpublished().is_none());
        }
    }
}

#[test]
fn a_name_stays_if_the_other_one_cannot_be_examined() {
    let scene = Scene::new();
    let nearest = Directory::open_nearest(&scene.root(), &open_gate()).unwrap();
    let directory = nearest.directory;
    let file = directory.create_file("only", OFlags::RDWR).unwrap();
    let too_long = "x".repeat(300);
    assert_eq!(directory.state_of(&too_long, &file), NameState::Unknown);
    let kept = directory.remove_second_name("only", &too_long, &file);
    assert!(matches!(kept, Err(NotRemoved::LastName(_))));
    assert!(scene.root().join("only").exists());
}

#[test]
fn a_final_name_is_not_called_safe_before_it_was_synced() {
    let scene = Scene::new();
    let (temporary, elsewhere) = (incomplete(&scene), moved(&scene));
    let linked = AtomicBool::new(false);
    let gate: Gate = Arc::new(move |step, name: &OsStr| match step {
        Step::Link if name == "s.h5" => {
            fs::rename(&temporary, &elsewhere).unwrap();
            linked.store(true, Ordering::Relaxed);
            Ok(())
        }
        Step::SyncDirectory if linked.load(Ordering::Relaxed) => Err(Errno::IO.into()),
        _ => Ok(()),
    });
    let error = segment(&scene, &gate).publish().unwrap_err();
    assert_eq!(error.step, PublishStep::SyncFinalName);
    assert_published(&error, &scene);
    assert_eq!(data(&error), scene.run().join("s.h5"));
    assert_eq!(error.state.durability, Durability::NotSynced);
}

#[test]
fn success_means_that_the_final_name_leads_to_the_recording() {
    for change in [Change::Replace, Change::Delete, Change::Move] {
        let scene = Scene::new();
        let changed = change_final_name(&scene, change);
        let gate = gate_after(REMOVED, Step::SyncDirectory, move || {
            changed();
            Ok(())
        });
        let error = segment(&scene, &gate).publish().unwrap_err();
        assert_eq!(error.step, PublishStep::Confirm);
        assert_published(&error, &scene);
        if change == Change::Move {
            assert_names_data(&error, &moved(&scene));
        } else {
            assert_eq!(error.state.data, DataLocation::Lost);
            assert!(error.to_string().ends_with("so it is lost"), "{error}");
        }
        assert!(error.into_unpublished().is_none());
    }
}

/// The last name of the file can be the link that the server denies.
#[test]
fn a_recording_that_was_collected_after_a_denied_link_is_not_given_back() {
    for errno in [Errno::ROFS, Errno::EXIST] {
        let scene = Scene::new();
        let (unfinished, collected) = (incomplete(&scene), moved(&scene));
        let published = scene.run().join("s.h5");
        let gate: Gate = Arc::new(move |step, name| {
            if (step, name) != (LINKED.0, OsStr::new(LINKED.1)) {
                return Ok(());
            }
            fs::hard_link(&unfinished, &collected)?;
            fs::remove_file(&unfinished)?;
            if errno == Errno::EXIST {
                fs::write(&published, FOREIGN)?;
            }
            Err(errno.into())
        });
        let error = segment(&scene, &gate).publish().unwrap_err();
        assert_eq!(error.state.published, Published::Unclear, "{errno}");
        assert!(error.into_unpublished().is_none(), "{errno}");
        assert_eq!(fs::read(moved(&scene)).unwrap(), FINISHED, "{errno}");
    }
}

/// Marking it as failed would damage a finished recording.
#[test]
fn a_published_recording_that_was_moved_is_not_given_back() {
    for (after, before, step) in [
        (LINKED, Step::SyncDirectory, PublishStep::SyncFinalName),
        (LINKED, Step::RemoveFile, PublishStep::RemoveTemporaryName),
        (REMOVED, Step::SyncDirectory, PublishStep::SyncRemoval),
    ] {
        let scene = Scene::new();
        let changed = change_final_name(&scene, Change::Move);
        let gate = gate_after(after, before, move || {
            changed();
            Err(Errno::IO.into())
        });
        let error = segment(&scene, &gate).publish().unwrap_err();
        assert_eq!(
            (error.step, error.state.final_name),
            (step, NameState::Missing)
        );
        assert_published(&error, &scene);
        if step != PublishStep::SyncRemoval {
            assert_names_data(&error, &incomplete(&scene));
        } else {
            assert_names_data(&error, &moved(&scene));
        }
        let text = error.to_string();
        assert!(
            text.contains("this name does not lead to it any more"),
            "{text}"
        );
        assert!(error.into_unpublished().is_none());
    }
}

/// The answer to a link is lost on the way from the server.
#[test]
fn a_recording_that_may_have_been_published_is_not_given_back() {
    for temporary_name_goes in [false, true] {
        let scene = Scene::new();
        let (temporary, to) = (incomplete(&scene), moved(&scene));
        let gate: Gate = Arc::new(move |step, name| {
            if (step, name) == (LINKED.0, OsStr::new(LINKED.1)) {
                // The link was created and collected already.
                fs::hard_link(&temporary, &to)?;
                if temporary_name_goes {
                    fs::remove_file(&temporary)?;
                }
                return Err(io::ErrorKind::TimedOut.into());
            }
            Ok(())
        });
        let error = segment(&scene, &gate).publish().unwrap_err();
        assert_unclear(&error);
        if temporary_name_goes {
            assert_eq!(error.state.data, DataLocation::Unknown);
        } else {
            assert_names_data(&error, &incomplete(&scene));
        }
        assert!(error.into_unpublished().is_none());
    }
}

#[track_caller]
fn assert_unclear(error: &PublishError) {
    let text = error.to_string();
    assert_eq!(error.state.published, Published::Unclear, "{text}");
    assert!(
        text.starts_with("it is not known whether the recording was published to "),
        "{text}"
    );
}

#[test]
fn only_an_error_that_proves_it_means_that_nothing_was_linked() {
    let stop = |errno: Errno| {
        let scene = Scene::new();
        let gate: Gate = Arc::new(move |step, name| match step {
            Step::Link if name == "s.h5" => Err(errno.into()),
            _ => Ok(()),
        });
        segment(&scene, &gate).publish().unwrap_err()
    };
    for errno in [
        Errno::PERM,
        Errno::OPNOTSUPP,
        Errno::NOSYS,
        Errno::MLINK,
        Errno::ACCESS,
        Errno::ROFS,
        Errno::NOSPC,
        Errno::DQUOT,
        Errno::NAMETOOLONG,
        Errno::XDEV,
        Errno::NOENT,
    ] {
        let error = stop(errno);
        assert_eq!(error.state.published, Published::No, "{error}");
        assert!(error.into_unpublished().is_some());
    }
    // A repeated request finds the name taken by the link of the first one,
    // which may be gone by the time the recorder looks.
    for errno in [
        Errno::IO,
        Errno::TIMEDOUT,
        Errno::STALE,
        Errno::INTR,
        Errno::EXIST,
    ] {
        let error = stop(errno);
        assert_unclear(&error);
        assert!(error.into_unpublished().is_none());
    }
}

/// A server can create the link, lose the answer and refuse the repeated
/// request.
#[test]
fn the_final_name_decides_before_the_error_of_the_link() {
    type Change = fn(&Scene) -> io::Result<()>;
    fn give_name(scene: &Scene) -> io::Result<()> {
        fs::hard_link(incomplete(scene), scene.run().join("s.h5"))
    }
    fn write_foreign(scene: &Scene) -> io::Result<()> {
        fs::write(scene.run().join("s.h5"), FOREIGN)
    }
    fn give_other_name(scene: &Scene) -> io::Result<()> {
        fs::hard_link(incomplete(scene), moved(scene))
    }
    fn close(scene: &Scene) -> io::Result<()> {
        fs::set_permissions(scene.run(), Permissions::from_mode(0o000))
    }
    use Published::{No, Unclear, Yes};
    // The result for an error that refuses the link, for a taken name and for
    // any other error.
    let mut cases: Vec<(&str, Change, [Published; 3])> = vec![
        ("this file", give_name, [Yes, Yes, Yes]),
        ("missing", |_| Ok(()), [No, Unclear, Unclear]),
        ("other file", write_foreign, [No, No, Unclear]),
        ("moved away", give_other_name, [Unclear; 3]),
        (
            "moved away and replaced",
            |scene| give_other_name(scene).and_then(|()| write_foreign(scene)),
            [Unclear; 3],
        ),
    ];
    if !geteuid().is_root() {
        cases.push(("unknown", close, [Unclear; 3]));
    }
    for (name, change, expected) in cases {
        for (errno, expected) in [Errno::ROFS, Errno::EXIST, Errno::IO]
            .into_iter()
            .zip(expected)
        {
            let context = format!("{name}, {errno}");
            let scene = Arc::new(Scene::new());
            let changed = Arc::clone(&scene);
            let gate: Gate = Arc::new(move |step, name| {
                if (step, name) == (LINKED.0, OsStr::new(LINKED.1)) {
                    change(&changed)?;
                    return Err(errno.into());
                }
                Ok(())
            });
            let result = segment(&scene, &gate).publish();
            fs::set_permissions(scene.run(), Permissions::from_mode(0o755)).unwrap();
            if expected == Yes {
                assert_eq!(result.unwrap(), scene.run().join("s.h5"), "{context}");
                assert_eq!(names(&scene.run()), ["s.h5".to_owned()].into(), "{context}");
                continue;
            }
            let error = result.unwrap_err();
            assert_eq!(error.step, PublishStep::Link, "{context}");
            assert_eq!(error.state.published, expected, "{context}");
            assert_eq!(fs::read(incomplete(&scene)).unwrap(), FINISHED, "{context}");
            assert_eq!(
                error.into_unpublished().is_some(),
                expected == No,
                "{context}"
            );
        }
    }
}

/// The second handle only helps to find a file that is moved later.
#[test]
fn a_recording_that_cannot_be_opened_again_is_published() {
    if geteuid().is_root() {
        return;
    }
    let scene = Scene::new();
    let segment = segment(&scene, &open_gate());
    let write_only = Permissions::from_mode(0o200);
    fs::set_permissions(segment.incomplete_path(), write_only).unwrap();
    let path = segment.publish().unwrap();
    assert_eq!(path, scene.run().join("s.h5"));
    fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
    assert_eq!(fs::read(path).unwrap(), FINISHED);
}

#[test]
fn a_name_that_leads_elsewhere_is_not_said_to_be_kept() {
    let scene = Scene::new();
    let (temporary, last) = (incomplete(&scene), scene.run().join("s.h5"));
    let foreign = scene.root().join("foreign");
    fs::write(&foreign, FOREIGN).unwrap();
    let gate = gate_after(LINKED, Step::SyncDirectory, move || {
        fs::remove_file(&last)?;
        fs::rename(&foreign, &temporary)
    });
    let error = segment(&scene, &gate).publish().unwrap_err();
    assert_eq!(error.step, PublishStep::CheckFinalName);
    assert_eq!(error.state.data, DataLocation::Lost);
    assert!(!error.to_string().contains("kept"), "{error}");
    assert_eq!(fs::read(incomplete(&scene)).unwrap(), FOREIGN);
}

/// A name that changes after the last step of publishing or storing.
#[test]
fn the_last_look_decides() {
    type Change = fn(&Path, &Path) -> io::Result<()>;
    let cases: [(Goal, Change, &str); 4] = [
        (
            Goal::Publish,
            |temporary, last| fs::rename(last, temporary),
            "s.incomplete.h5",
        ),
        (
            Goal::Publish,
            |_, last| fs::rename(last, last.with_file_name("x")),
            "x",
        ),
        (
            Goal::Keep,
            |temporary, last| fs::rename(temporary, last),
            "s.h5",
        ),
        (
            Goal::Keep,
            |temporary, last| fs::hard_link(temporary, last),
            "s.incomplete.h5",
        ),
    ];
    for (goal, change, name) in cases {
        let scene = Scene::new();
        let nearest = Directory::open_nearest(&scene.root(), &open_gate()).unwrap();
        let directory = Arc::new(nearest.directory);
        let [temporary, last] = ["s.incomplete.h5", "s.h5"];
        let created = Staged::create(&directory, temporary.to_owned(), last.to_owned());
        let mut staged = created.unwrap();
        staged.write(FINISHED).unwrap();
        let result = match goal {
            Goal::Publish => staged.give_final_name(),
            Goal::Keep => staged.store(),
        };
        assert!(result.is_ok());
        change(&scene.root().join(temporary), &scene.root().join(last)).unwrap();
        let error = staged.conclude(goal, result).unwrap_err();
        assert_eq!(error.step, PublishStep::Confirm);
        assert_eq!(error.state.data, DataLocation::At(scene.root().join(name)));
    }
}

/// The caller can change what the error says, but not what happened.
#[test]
fn a_changed_error_does_not_give_a_published_recording_back() {
    let scene = Scene::new();
    let gate = gate_after(LINKED, Step::SyncDirectory, || Err(Errno::IO.into()));
    let mut error = segment(&scene, &gate).publish().unwrap_err();
    error.state.published = Published::No;
    error.state.final_name = NameState::Missing;
    error.step = PublishStep::SyncFile;
    assert!(error.into_unpublished().is_none());
}

/// The server removed the name and its answer was lost.
#[test]
fn a_removed_name_is_not_said_to_remain() {
    let scene = Scene::new();
    let temporary = incomplete(&scene);
    let gate: Gate = Arc::new(move |step, name| {
        if (step, name) == (REMOVED.0, OsStr::new(REMOVED.1)) {
            fs::remove_file(&temporary)?;
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(())
    });
    let error = segment(&scene, &gate).publish().unwrap_err();
    assert_published(&error, &scene);
    assert!(
        error.to_string().contains("s.incomplete.h5 may return: "),
        "{error}"
    );
}

type Finish = fn(SegmentFile) -> Result<PathBuf, PublishError>;
const FINISHES: [Finish; 2] = [SegmentFile::publish, SegmentFile::keep_incomplete];

#[test]
fn a_final_name_given_by_another_program_is_no_publication() {
    type Change = fn(PathBuf, PathBuf) -> io::Result<()>;
    // Only the recorder syncs a final name after giving it.
    let changes: [(Change, &str, Durability); 2] = [
        (
            |from, to| fs::rename(from, to),
            "s.h5",
            Durability::NotSynced,
        ),
        (
            |from, to| fs::hard_link(from, to),
            "s.incomplete.h5",
            Durability::Synced,
        ),
    ];
    for (change, name, durability) in changes {
        for finish in FINISHES {
            let scene = Scene::new();
            let segment = segment(&scene, &open_gate());
            change(segment.incomplete_path(), segment.path()).unwrap();
            let error = finish(segment).unwrap_err();
            assert_eq!(
                (error.step, error.state.published, error.state.final_name),
                (
                    PublishStep::CheckTemporaryName,
                    Published::No,
                    NameState::ThisFile
                )
            );
            assert!(
                error
                    .to_string()
                    .starts_with("recording artifact replaced or linked: "),
                "{error}"
            );
            assert_eq!(error.state.durability, durability);
            assert_names_data(&error, &scene.run().join(name));
            assert!(error.into_unpublished().is_some());
        }
    }
}

#[test]
fn the_data_is_synced_before_a_problem_with_its_name_is_reported() {
    for finish in FINISHES {
        for (keeps_name, durability) in [(true, Durability::Synced), (false, Durability::NotSynced)]
        {
            let scene = Scene::new();
            let (gate, steps) = gate_that_records();
            let segment = segment(&scene, &gate);
            let second = scene.run().join("second");
            fs::hard_link(segment.incomplete_path(), &second).unwrap();
            if !keeps_name {
                fs::remove_file(&second).unwrap();
                fs::rename(segment.incomplete_path(), &second).unwrap();
            }
            steps.lock().unwrap().clear();
            let error = finish(segment).unwrap_err();
            assert_eq!(error.step, PublishStep::CheckTemporaryName);
            assert_eq!(
                *steps.lock().unwrap(),
                [
                    (Step::SyncFile, "s.incomplete.h5".to_owned()),
                    (Step::SyncDirectory, RUN.to_owned())
                ]
            );
            assert_eq!(error.state.durability, durability);
            assert_eq!(
                error
                    .to_string()
                    .ends_with("It may be lost in a power failure"),
                !keeps_name,
                "{error}"
            );
            let path = if keeps_name {
                incomplete(&scene)
            } else {
                second
            };
            assert_names_data(&error, &path);
        }
    }
}

/// What the disk did store is worth nothing without a name.
#[test]
fn the_name_is_synced_even_if_the_data_is_not() {
    for finish in FINISHES {
        let scene = Scene::new();
        let (record, steps) = gate_that_records();
        let gate: Gate = Arc::new(move |step, name| {
            record(step, name)?;
            match step {
                Step::SyncFile if name == "s.incomplete.h5" => Err(Errno::IO.into()),
                _ => Ok(()),
            }
        });
        let error = finish(segment(&scene, &gate)).unwrap_err();
        assert_eq!(error.step, PublishStep::SyncFile);
        assert_eq!(
            steps.lock().unwrap().last(),
            Some(&(Step::SyncDirectory, RUN.to_owned()))
        );
    }
}

#[test]
fn a_failed_sync_says_what_a_power_failure_can_do() {
    let scene = Scene::new();
    let (run, error) = (scene.run(), io::Error::from(Errno::IO));
    let (published, incomplete) = (run.join("s.h5"), run.join("s.incomplete.h5"));
    let (published, incomplete) = (published.display(), incomplete.display());
    let written = (Step::SyncFile, "s.incomplete.h5");
    for (after, step, durability, text) in [
        (
            written,
            PublishStep::SyncTemporaryName,
            Durability::NotSynced,
            format!(
                "cannot store the recording {published}: {error}. Its data is in {incomplete}. \
                 It may be lost in a power failure"
            ),
        ),
        (
            LINKED,
            PublishStep::SyncFinalName,
            Durability::Synced,
            format!(
                "recording published to {published}, but this name may not survive a power \
                 failure: {error}"
            ),
        ),
        (
            REMOVED,
            PublishStep::SyncRemoval,
            Durability::Synced,
            format!(
                "recording published to {published}, but incomplete link {incomplete} may return \
                 after a power failure: {error}"
            ),
        ),
    ] {
        let gate = gate_after(after, Step::SyncDirectory, || Err(Errno::IO.into()));
        let error = segment(&scene, &gate).publish().unwrap_err();
        assert_eq!((error.step, error.state.durability), (step, durability));
        assert_eq!(error.to_string(), text);
        assert_eq!(
            error.into_unpublished().is_some(),
            step == PublishStep::SyncTemporaryName
        );
        fs::remove_dir_all(&run).unwrap();
    }
}

/// Keeps this process from entering the directories above the run while
/// `finish` stores the segment.
fn finish_unreachable(
    scene: &Scene,
    segment: SegmentFile,
    finish: Finish,
) -> Result<PathBuf, PublishError> {
    let closed = scene.root().join("data");
    fs::set_permissions(&closed, Permissions::from_mode(0o000)).unwrap();
    let result = finish(segment);
    fs::set_permissions(&closed, Permissions::from_mode(0o755)).unwrap();
    result
}

#[test]
fn a_path_that_cannot_be_entered_is_still_the_right_one() {
    if geteuid().is_root() {
        return;
    }
    for (finish, name) in FINISHES.into_iter().zip(["s.h5", "s.incomplete.h5"]) {
        let scene = Scene::new();
        let segment = segment(&scene, &open_gate());
        let path = finish_unreachable(&scene, segment, finish).unwrap();
        assert_eq!(path, scene.run().join(name));
        assert_eq!(fs::read(path).unwrap(), FINISHED);
    }

    let scene = Scene::new();
    let gate: Gate = Arc::new(|step, name| match step {
        Step::Link if name == "s.h5" => Err(Errno::NOSPC.into()),
        _ => Ok(()),
    });
    let segment = segment(&scene, &gate);
    let error = finish_unreachable(&scene, segment, SegmentFile::publish).unwrap_err();
    assert_names_data(&error, &incomplete(&scene));
}

#[test]
fn a_recording_with_an_unknown_name_is_not_called_lost() {
    for unreachable in [false, true] {
        for finish in FINISHES {
            let scene = Scene::new();
            let segment = segment(&scene, &open_gate());
            let kept = scene.run().join("kept.h5");
            fs::hard_link(segment.incomplete_path(), &kept).unwrap();
            fs::remove_file(segment.incomplete_path()).unwrap();
            // Linux gives this path for the file whose name was removed.
            let foreign = scene.run().join("s.incomplete.h5 (deleted)");
            fs::write(foreign, FOREIGN).unwrap();
            let error = if unreachable {
                finish_unreachable(&scene, segment, finish)
            } else {
                finish(segment)
            }
            .unwrap_err();
            assert_eq!(error.state.data, DataLocation::Unknown);
            let text = error.to_string();
            assert!(
                text.contains("Where its data is now is not known"),
                "{text}"
            );
            assert!(!text.contains("so it is lost"), "{text}");
            assert_eq!(fs::read(kept).unwrap(), FINISHED);
        }
    }
}

/// The system gives no path for the run directory if it is longer than a page.
fn move_out_of_reach(scene: &Scene) {
    let mut inner = scene.root().join("data");
    for branch in ["a", "b", "c"] {
        let top = scene.root().join(branch);
        let bottom = (0..8).fold(top.clone(), |path, _| path.join(branch.repeat(250)));
        fs::create_dir_all(&bottom).unwrap();
        fs::rename(inner, bottom.join("inner")).unwrap();
        inner = top;
    }
}

#[test]
fn stored_settings_without_a_known_path_stay() {
    for revision in [0, 1] {
        let scene = Scene::new();
        let mut run = RunDirectory::create(&scene.recordings(), start()).unwrap();
        let handle = fs::File::open(scene.run()).unwrap();
        move_out_of_reach(&scene);
        let error = run.save_settings(revision, SETTINGS[0]).unwrap_err();
        assert_eq!(error.retained, [Retained::Unknown]);
        let text = error.to_string();
        assert!(
            text.contains("the settings are complete, but the system gives no path"),
            "{text}"
        );
        assert!(text.contains("whose path is not known"), "{text}");
        let Ok(Removal::Kept(_)) = run.remove_unused(None) else {
            panic!("the settings are worth keeping");
        };
        let directory = handle_path(&handle);
        let name = ["effective-session.toml", "effective-session-0001.toml"][revision as usize];
        assert_eq!(names(&directory), [name.to_owned()].into());
        assert_eq!(
            fs::read(directory.join(name)).unwrap(),
            SETTINGS[0].as_bytes()
        );
    }
}

#[test]
fn settings_that_lose_their_name_at_the_end_are_not_said_to_be_stored() {
    let scene = Scene::new();
    let (settings, moved) = (scene.run().join("effective-session.toml"), moved(&scene));
    let to = moved.clone();
    let removed = (Step::RemoveFile, "effective-session.toml.incomplete");
    let gate = gate_after(removed, Step::SyncDirectory, move || {
        fs::rename(&settings, &to)
    });
    let mut run = RunDirectory::create_with(&scene.recordings(), start(), &gate).unwrap();
    let error = run.save_settings(0, SETTINGS[0]).unwrap_err();
    assert_eq!(error.retained, [Retained::At(moved)]);
    assert!(!error.to_string().contains("are complete"), "{error}");
}

#[test]
fn a_stored_recording_without_a_known_path_is_reported() {
    for (finish, published) in FINISHES.into_iter().zip([Published::Yes, Published::No]) {
        let scene = Scene::new();
        let segment = segment(&scene, &open_gate());
        move_out_of_reach(&scene);
        let error = finish(segment).unwrap_err();
        assert_eq!(error.step, PublishStep::Confirm);
        assert_eq!(error.state.published, published);
        assert_eq!(error.state.data, DataLocation::Unknown);
        assert_eq!(error.state.durability, Durability::Synced);
        let text = error.to_string();
        assert!(!text.contains("cannot store"), "{text}");
        assert!(!text.contains("no path leads to it"), "{text}");
        assert!(text.contains("the system gives no path for it"), "{text}");
    }
}

#[test]
fn a_file_whose_name_cannot_be_synced_is_removed_or_named() {
    for removable in [true, false] {
        let scene = Scene::new();
        let created = (Step::CreateFile, "s.incomplete.h5");
        let sync = gate_after(created, Step::SyncDirectory, || Err(Errno::IO.into()));
        let gate: Gate = Arc::new(move |step, name| {
            sync(step, name)?;
            match step {
                Step::RemoveFile if name == "s.incomplete.h5" && !removable => {
                    Err(Errno::ACCESS.into())
                }
                _ => Ok(()),
            }
        });
        let mut run = RunDirectory::create_with(&scene.recordings(), start(), &gate).unwrap();
        let error = run.reserve("s").unwrap().create().unwrap_err();
        assert_eq!(error.source.raw_os_error(), Some(Errno::IO.raw_os_error()));
        let remains = format!(". Still there: {}", incomplete(&scene).display());
        assert_eq!(error.retained.is_empty(), removable);
        assert_eq!(error.to_string().ends_with(&remains), !removable, "{error}");
        assert_eq!(incomplete(&scene).exists(), !removable);
    }
}

/// The new file is moved away or linked before it can be removed again.
#[test]
fn a_file_of_a_failed_attempt_is_reported_wherever_it_is() {
    type Change = fn(&Path, &Path) -> io::Result<()>;
    let cases: [(Change, Option<&str>); 4] = [
        (
            |from, run| fs::rename(from, run.join("inside")),
            Some("inside"),
        ),
        (
            |from, run| fs::hard_link(from, run.join("inside")),
            Some("inside"),
        ),
        (
            |from, run| fs::rename(from, run.with_file_name("outside")),
            Some("../outside"),
        ),
        (
            |from, run| fs::hard_link(from, run.with_file_name("outside")),
            None,
        ),
    ];
    for (change, place) in cases {
        let scene = Scene::new();
        let (run, temporary) = (scene.run(), incomplete(&scene));
        let created = (Step::CreateFile, "s.incomplete.h5");
        let gate = gate_after(created, Step::SyncDirectory, move || {
            change(&temporary, &run)?;
            Err(Errno::IO.into())
        });
        let mut run = RunDirectory::create_with(&scene.recordings(), start(), &gate).unwrap();
        let error = run.reserve("s").unwrap().create().unwrap_err();
        let expected = match place {
            Some(place) => Retained::At(fs::canonicalize(scene.run().join(place)).unwrap()),
            None => Retained::Unknown,
        };
        assert_eq!(error.retained, [expected]);
        assert!(error.to_string().contains(". Still there: "), "{error}");
        assert!(!incomplete(&scene).exists());
    }
}

/// Network file systems keep a removed file that is still open.
#[test]
fn a_hidden_name_that_goes_with_the_open_file_is_no_leftover() {
    for (hidden, reported) in [(".nfs0001", 0), (".fuse_hidden01", 0), (".other", 1)] {
        let scene = Scene::new();
        let nearest = Directory::open_nearest(&scene.root(), &open_gate()).unwrap();
        let file = nearest.directory.create_file("f", OFlags::RDWR).unwrap();
        fs::rename(scene.root().join("f"), scene.root().join(hidden)).unwrap();
        let left = nearest.directory.discard_file(&["f"], &[&file]);
        assert_eq!(left.len(), reported, "{hidden}");
    }
}

/// Directories in `/proc` and pipes refuse to be synced, so an error proves
/// that the system was asked.
#[test]
fn a_sync_reaches_the_system() {
    let process = PathBuf::from(format!("/proc/{}", std::process::id()));
    let nearest = Directory::open_nearest(&process, &open_gate()).unwrap();
    assert!(nearest.missing.is_empty());
    let directory = nearest.directory;
    assert!(directory.sync().is_err());
    let (pipe, _writer) = io::pipe().unwrap();
    let pipe = fs::File::from(std::os::fd::OwnedFd::from(pipe));
    assert!(directory.sync_file("pipe", &pipe).is_err());
}

/// An earlier run may have created a directory and have been killed, or have
/// failed, before the name of the directory was on the disk.
#[test]
fn nothing_is_recorded_below_a_directory_whose_name_is_not_synced() {
    let scene = Scene::new();
    let recordings = scene.root().join("new/recordings");
    let gate = gate_after((Step::CreateDirectory, "new"), Step::SyncDirectory, || {
        Err(Errno::IO.into())
    });
    let error = RunDirectory::create_with(&recordings, start(), &gate).err();
    assert!(matches!(error, Some(OutputError::Access { .. })));
    assert!(scene.root().join("new").is_dir());

    let root = scene.root().file_name().unwrap().to_owned();
    let gate: Gate = Arc::new(move |step, name| match step {
        Step::SyncDirectory if name == root => Err(Errno::IO.into()),
        _ => Ok(()),
    });
    let checked = check_with(&recordings, &gate).unwrap_err();
    let created = RunDirectory::create_with(&recordings, start(), &gate).err();
    assert_eq!(checked.to_string(), created.unwrap().to_string());
    assert!(!recordings.exists());

    fs::create_dir(&recordings).unwrap();
    let (gate, steps) = gate_that_records();
    RunDirectory::create_with(&recordings, start(), &gate).unwrap();
    let steps = steps.lock().unwrap();
    let position = |wanted: (Step, &str)| {
        let mut steps = steps.iter();
        steps.position(|(step, name)| (*step, &**name) == wanted)
    };
    let created = position((Step::CreateDirectory, RUN)).unwrap();
    let root = scene.root();
    for directory in [root.file_name().unwrap().to_str().unwrap(), "new"] {
        assert!(position((Step::SyncDirectory, directory)).unwrap() < created);
    }
}

/// Where the device changes, another disk can begin.
#[test]
fn only_directories_on_the_same_device_are_synced() {
    let (own, other) = (Some(1), Some(2));
    let cases: [(&[Option<u64>], usize); 8] = [
        (&[], 0),
        (&[own, own], 2),
        (&[other, own, own], 2),
        (&[other], 0),
        // The way to the directory begins at the last change.
        (&[own, other], 0),
        (&[own, other, own], 1),
        // It is not known what this one is on.
        (&[own, None, own], 1),
        (&[own, None], 0),
    ];
    for (above, expected) in cases {
        assert_eq!(on_same_device(above, 1), expected, "{above:?}");
    }

    let scene = Scene::new();
    let recordings = scene.recordings();
    fs::create_dir_all(&recordings).unwrap();
    let gate: Gate = Arc::new(|step, name| match step {
        Step::SyncDirectory if name == "data" => Err(Errno::IO.into()),
        _ => Ok(()),
    });
    let mut nearest = Directory::open_nearest(&recordings, &gate).unwrap();
    assert!(nearest.sync().is_err());
    let data = nearest.above.last_mut().unwrap();
    data.device = data.device.map(|device| device + 1);
    nearest.sync().unwrap();
}

/// No recorder can have created anything in such a directory.
#[test]
fn a_directory_above_that_needs_no_sync_is_not_in_the_way() {
    let scene = Scene::new();
    let above = scene.root().join("above");
    let recordings = above.join("recordings");
    fs::create_dir_all(&recordings).unwrap();
    // This is how a file system answers that cannot sync directories.
    let gate: Gate = Arc::new(|step, name| match step {
        Step::SyncDirectory if name == "above" => Err(Errno::INVAL.into()),
        _ => Ok(()),
    });
    RunDirectory::create_with(&recordings, start(), &gate).unwrap();
    if geteuid().is_root() {
        return;
    }
    // One can only be read and one only be written.
    for (second, mode) in [(1, 0o555), (2, 0o333)] {
        let gate: Gate = Arc::new(|step, name| match step {
            Step::SyncDirectory if name == "above" => Err(Errno::IO.into()),
            _ => Ok(()),
        });
        fs::set_permissions(&above, Permissions::from_mode(mode)).unwrap();
        let time = start() + Duration::from_secs(second);
        let created = RunDirectory::create_with(&recordings, time, &gate);
        fs::set_permissions(&above, Permissions::from_mode(0o755)).unwrap();
        assert!(created.is_ok(), "{mode:o}");
    }
}

#[test]
fn every_new_name_is_synced_at_once() {
    let scene = Scene::new();
    let (gate, steps) = gate_that_records();
    record(&scene.recordings(), &gate, || ());
    let steps = steps.lock().unwrap();
    let root = scene.root();
    let root = root.file_name().unwrap().to_str().unwrap();
    for (step, name, directory) in [
        (Step::CreateDirectory, "data", root),
        (Step::CreateDirectory, "recordings", "data"),
        (Step::CreateDirectory, RUN, "recordings"),
        (Step::CreateFile, "runtime.jsonl", RUN),
        (Step::CreateFile, "effective-session.toml.incomplete", RUN),
        (Step::Link, "effective-session.toml", RUN),
        (Step::CreateFile, "finished.incomplete.h5", RUN),
        (Step::Link, "finished.h5", RUN),
        (Step::CreateFile, "unfinished.incomplete.h5", RUN),
        // A second time, because the file may have been moved while it was
        // written.
        (Step::SyncFile, "unfinished.incomplete.h5", RUN),
    ] {
        let at = steps
            .iter()
            .position(|seen| *seen == (step, name.to_owned()))
            .unwrap();
        let next = steps[at + 1..]
            .iter()
            .find(|(step, _)| *step != Step::OpenDirectory);
        assert_eq!(
            next,
            Some(&(Step::SyncDirectory, directory.to_owned())),
            "{step:?} {name}"
        );
    }
}
