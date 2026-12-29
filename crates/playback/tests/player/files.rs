use crate::{
    browser::Browser,
    synthetic::{Camera, Recording},
};
use cam_recorder_playback::{Collection, Directory, Sources};
#[cfg(unix)]
use cam_recorder_web::Method;
use std::{
    collections::HashMap,
    fs,
    path::Path,
    thread,
    time::{Duration, Instant},
};

/// Which recording the shown image belongs to.
fn shade(browser: &Browser, id: &str) -> Result<u16, String> {
    let shown = browser.frame(id, 3, "recorded")?;
    let picture = shown.picture(0).unwrap();
    let camera = Camera::new(1, 0..10);
    let shade = (0..100).find(|&shade| camera.samples(shade, 3) == picture.samples);
    Ok(shade.unwrap())
}

#[track_caller]
fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !condition() {
        assert!(Instant::now() < end, "{what}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// A new file always has another time of modification than the old one.
fn replace(path: &Path, shade: u16) {
    let new = path.with_extension("new");
    Recording::simple(shade).write(&new);
    fs::rename(new, path).unwrap();
}

/// Writes other content of the same length into the same file. Many programs that
/// copy give the file the time of the original.
fn overwrite(path: &Path, shade: u16) {
    // Clocks of file systems can stand still for some milliseconds.
    thread::sleep(Duration::from_millis(30));
    // The path is a part of the content.
    let other = path.with_extension("xx");
    Recording::simple(shade).write(&other);
    let content = fs::read(&other).unwrap();
    fs::remove_file(other).unwrap();
    let before = fs::metadata(path).unwrap();
    assert_eq!(content.len() as u64, before.len());
    fs::write(path, content).unwrap();
    // Nothing else than the length and this time is known on other systems.
    if cfg!(unix) {
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(before.modified().unwrap()).unwrap();
    }
}

#[test]
fn files_come_before_the_directory_and_nothing_is_listed_twice() {
    let directory = tempfile::tempdir().unwrap();
    let path = |name: &str| directory.path().join(name);
    for (name, shade) in [("clip10.h5", 1), ("clip2.h5", 2), ("b.h5", 3)] {
        Recording::simple(shade).write(&path(name));
    }
    fs::write(path("broken.h5"), "no recording").unwrap();
    let browser = Browser::open(Sources {
        files: vec![path("missing.h5"), path("clip10.h5"), path("clip10.h5")],
        directory: Some(Directory {
            path: directory.path().into(),
            recursive: false,
        }),
        watch: false,
    })
    .unwrap();
    wait_until("all files are checked", || {
        browser.names().iter().all(|(_, state)| state != "pending")
    });
    let names = browser.names();
    let expected = [
        ("missing.h5", "failed"),
        ("clip10.h5", "ready"),
        ("b.h5", "ready"),
        ("broken.h5", "failed"),
        ("clip2.h5", "ready"),
    ];
    assert_eq!(
        names,
        expected.map(|(name, state)| (name.to_owned(), state.to_owned()))
    );
    // The first one that opens is shown.
    assert_eq!(browser.recording()["label"], "clip10.h5");
}

#[cfg(unix)]
#[test]
fn a_watched_link_does_not_take_the_command_line_path_or_its_session_log() {
    let directory = tempfile::tempdir().unwrap();
    let watched = directory.path().join("watched");
    fs::create_dir(&watched).unwrap();
    let path = directory.path().join("original.h5");
    let recording = Recording::simple(1);
    recording.write(&path);
    let browser = Browser::open(Sources {
        files: vec![path.clone()],
        directory: Some(Directory {
            path: watched.clone(),
            recursive: false,
        }),
        watch: true,
    })
    .unwrap();
    let id = browser.recording()["recording_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let link = watched.join("link.h5");
    fs::hard_link(&path, &link).unwrap();
    Recording::simple(3).write(&watched.join("other.h5"));
    wait_until("the directory was read", || {
        !browser.ids("other.h5").is_empty()
    });
    assert_eq!(browser.ids("original.h5"), std::slice::from_ref(&id));
    assert!(browser.ids("link.h5").is_empty());
    fs::write(path.with_file_name("runtime.jsonl"), recording.log(&path)).unwrap();
    assert_eq!(browser.select(&id).unwrap()["alignment"], "timestamps");

    fs::remove_file(&path).unwrap();
    wait_until("the recording moved", || {
        browser.ids("link.h5") == std::slice::from_ref(&id)
    });
    Recording::simple(2).write(&path);
    wait_until("the old path is checked again", || {
        !browser.ids("original.h5").is_empty()
    });
    assert_eq!(shade(&browser, &id), Ok(1));
    assert_eq!(shade(&browser, &browser.ids("original.h5")[0]), Ok(2));
}

/// Opening all recordings of a large directory would take long.
#[test]
fn only_the_first_recordings_are_searched_for_one_that_can_be_aligned() {
    for (aligned, selected) in [(5, "05.h5"), (30, "00.h5")] {
        let directory = tempfile::tempdir().unwrap();
        for number in 0..40 {
            let path = directory.path().join(format!("{number:02}.h5"));
            if number == aligned {
                Recording::simple(number).write_with_log(&path);
            } else {
                Recording::simple(number).write(&path);
            }
        }
        let browser = Browser::watching(directory.path());
        assert_eq!(browser.recording()["label"], selected);
    }
}

#[test]
fn nothing_to_show_is_an_error_with_all_reasons() {
    let directory = tempfile::tempdir().unwrap();
    let path = |name: &str| directory.path().join(name);
    let mut unfinished = Recording::simple(0);
    unfinished.completion_state = "incomplete";
    unfinished.write(&path("unfinished.h5"));
    unfinished.completion_state = "verification_failed";
    unfinished.write(&path("a.incomplete.h5"));
    let sources = |files: &[&str]| Sources {
        files: files.iter().map(|name| path(name)).collect(),
        ..Sources::default()
    };
    let error = Browser::open(sources(&["unfinished.h5", "a.incomplete.h5", "missing.h5"]));
    let error = error.err().unwrap();
    for part in [
        "publication is not complete",
        "a.incomplete.h5: recording publication is not complete",
        "missing.h5: cannot read",
    ] {
        assert!(error.contains(part), "{error}");
    }

    let empty = tempfile::tempdir().unwrap();
    let error = Browser::open(Sources {
        directory: Some(Directory {
            path: empty.path().into(),
            recursive: true,
        }),
        ..Sources::default()
    });
    assert_eq!(error.err().unwrap(), "no completed HDF5 recordings found");
}

/// Copies a file piece by piece while the browser asks for it.
#[test]
fn a_file_that_is_being_copied_is_never_shown_and_then_becomes_ready() {
    let (source, watched) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let path = source.path().join("clip.h5");
    Recording::simple(7).write(&path);
    let content = fs::read(&path).unwrap();

    let browser = Browser::watching(watched.path());
    assert!(browser.recording().is_null());
    let copy = watched.path().join("clip.h5");
    let pieces = 30;
    for piece in 1..=pieces {
        fs::write(&copy, &content[..content.len() * piece / pieces]).unwrap();
        browser.list();
        for id in browser.ids("clip.h5") {
            match browser.select(&id) {
                Ok(_) => assert_eq!((piece, shade(&browser, &id)), (pieces, Ok(7))),
                Err(problem) => assert!(!problem.is_empty()),
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    wait_until("the file is complete", || {
        browser.names() == [("clip.h5".to_owned(), "ready".to_owned())]
    });
    let id = browser.ids("clip.h5").remove(0);
    browser.select(&id).unwrap();
    assert_eq!(shade(&browser, &id), Ok(7));
}

#[test]
fn a_replaced_recording_goes_on_while_it_is_open_and_the_new_one_has_its_own_id() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("a.h5");
    Recording::simple(1).write(&path);
    let browser = Browser::watching(directory.path());
    let old = browser.recording()["recording_id"]
        .as_str()
        .unwrap()
        .to_owned();

    replace(&path, 2);
    wait_until("the new file is ready", || {
        assert_eq!(shade(&browser, &old), Ok(1));
        let ready = ("a.h5".to_owned(), "ready".to_owned());
        browser.names() == [("a.h5".to_owned(), "gone".to_owned()), ready]
    });
    // Nobody but the operator changes what is shown.
    assert_eq!(browser.recording()["recording_id"], *old);
    let new = browser.ids("a.h5").remove(1);
    assert_eq!(shade(&browser, &new), Ok(2));
    assert_eq!(shade(&browser, &old), Ok(1));

    // The old one closes when two others are used.
    browser.select(&new).unwrap();
    Recording::simple(3).write(&directory.path().join("b.h5"));
    wait_until("another file is ready", || browser.ids("b.h5").len() == 1);
    let other = browser.ids("b.h5").remove(0);
    assert_eq!(shade(&browser, &other), Ok(3));
    let error = "the file of this recording was deleted, moved or replaced";
    assert_eq!(shade(&browser, &old), Err(error.into()));
    assert_eq!(browser.select(&old).unwrap_err(), error);
    assert_eq!(browser.ids("a.h5"), [new]);
}

#[test]
fn a_replaced_recording_that_is_closed_is_refused_even_without_watching() {
    let directory = tempfile::tempdir().unwrap();
    let paths = ["a.h5", "b.h5", "c.h5"].map(|name| directory.path().join(name));
    for (shade, path) in (1..).zip(&paths) {
        Recording::simple(shade).write(path);
    }
    let browser = Browser::of_files(&[&paths[0], &paths[1], &paths[2]]);
    let ids = ["a.h5", "b.h5", "c.h5"].map(|name| browser.ids(name).remove(0));
    assert_eq!(shade(&browser, &ids[1]), Ok(2));
    assert_eq!(shade(&browser, &ids[2]), Ok(3));

    replace(&paths[1], 9);
    let error = shade(&browser, &ids[1]).unwrap_err();
    assert!(error.contains("replaced"), "{error}");
    assert_eq!(shade(&browser, &browser.ids("b.h5")[0]), Ok(9));
    assert_ne!(browser.ids("b.h5")[0], ids[1]);
}

#[test]
fn a_deleted_recording_goes_on_while_it_is_open() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("a.h5");
    Recording::simple(1).write(&path);
    let browser = Browser::watching(directory.path());
    let id = browser.ids("a.h5").remove(0);
    fs::remove_file(&path).unwrap();
    wait_until("the deletion is noticed", || browser.names()[0].1 == "gone");
    assert_eq!(shade(&browser, &id), Ok(1));
}

/// The recorder never does this, but a copy over an existing file does.
#[test]
fn a_recording_that_is_overwritten_while_it_is_open_is_not_shown_any_more() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("a.h5");
    Recording::simple(1).write(&path);
    let browser = Browser::of_files(&[&path]);
    let id = browser.ids("a.h5").remove(0);
    assert_eq!(shade(&browser, &id), Ok(1));
    overwrite(&path, 2);
    let error = shade(&browser, &id).unwrap_err();
    assert!(error.contains("another file has replaced"), "{error}");
    assert_eq!(shade(&browser, &browser.ids("a.h5")[0]), Ok(2));
}

#[test]
fn overwriting_the_selection_leaves_no_default_recording() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("a.h5");
    Recording::simple(1).write(&path);
    let browser = Browser::of_files(&[&path]);
    let old = browser.recording()["recording_id"]
        .as_str()
        .unwrap()
        .to_owned();

    overwrite(&path, 2);
    assert!(browser.recording().is_null());
    assert!(browser.recording().is_null());
    assert!(browser.select(&old).is_err());
    let new = &browser.ids("a.h5")[0];
    assert_eq!(shade(&browser, new), Ok(2));
    browser.select(new).unwrap();
    fs::write(&path, "partial copy").unwrap();
    assert!(browser.recording().is_null());
}

/// The images of camera 2 belong to other pulses then, and nothing else shows it.
#[cfg(unix)]
#[test]
fn a_recording_with_other_transfer_times_is_aligned_again() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("a.h5");
    let mut recording = Recording::simple(0);
    recording.write_with_log(&path);
    let browser = Browser::of_files(&[&path]);
    let old = browser.ids("a.h5").remove(0);
    assert!(browser.frame(&old, 1, "timestamps").is_ok());

    let time = fs::metadata(&path).unwrap().modified().unwrap();
    for frame in &mut recording.cameras[1].frames {
        frame.pulse += 1;
    }
    recording.write(&path);
    let file = fs::File::options().write(true).open(&path).unwrap();
    file.set_modified(time).unwrap();
    assert!(browser.frame(&old, 1, "timestamps").is_err());
    let new = browser.ids("a.h5").remove(0);
    let shown = browser.frame(&new, 1, "timestamps").unwrap();
    let samples = shown.picture(1).unwrap().samples;
    assert_eq!(samples, recording.cameras[1].samples(0, 0));
}

/// The match is the same, but the recording does not prove it any more.
#[cfg(unix)]
#[test]
fn a_recording_that_contradicts_itself_since_is_another_one() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("a.h5");
    let mut recording = Recording::simple(0);
    recording.write_with_log(&path);
    let browser = Browser::of_files(&[&path]);
    let old = browser.ids("a.h5").remove(0);
    assert!(browser.frame(&old, 1, "timestamps").is_ok());

    let time = fs::metadata(&path).unwrap().modified().unwrap();
    recording.cameras[1].frames[4].host_error_ns = 1000;
    recording.write(&path);
    let file = fs::File::options().write(true).open(&path).unwrap();
    file.set_modified(time).unwrap();
    assert!(browser.frame(&old, 1, "timestamps").is_err());
    let new = browser.ids("a.h5").remove(0);
    assert_ne!(new, old);
    assert!(browser.frame(&new, 1, "timestamps").is_err());
}

#[test]
fn keeping_a_clip_open_cannot_give_it_another_recordings_id() {
    let directory = tempfile::tempdir().unwrap();
    let paths = ["a.h5", "b.h5"].map(|name| directory.path().join(name));
    Recording::simple(1).write_with_log(&paths[0]);
    Recording::simple(2).write(&paths[1]);
    let open = |files| {
        Collection::open(Sources {
            files,
            ..Sources::default()
        })
        .unwrap()
    };
    let collection = open(paths.to_vec());
    let first = collection.selected().unwrap();
    let second = collection.overview().recordings[1].id;
    let wrong = collection.clip(first).unwrap();
    collection.keep_open(second, &wrong);

    let other = open(vec![paths[1].clone(), paths[0].clone()]);
    collection.keep_open(second, &other.clip(second).unwrap());
    let browser = Browser {
        player: cam_recorder_playback::Player::new(collection),
    };
    assert_eq!(shade(&browser, &second.0.to_string()), Ok(2));
}

/// The log arrives while a request that opened the recording before still works.
#[test]
fn a_request_from_before_the_log_does_not_take_the_alignment_back() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("a.h5");
    let recording = Recording::simple(0);
    recording.write(&path);
    let collection = Collection::open(Sources {
        files: vec![path.clone()],
        ..Sources::default()
    });
    let collection = collection.unwrap();
    let id = collection.selected().unwrap();
    let old = collection.clip(id).unwrap();
    assert!(old.usual_order().is_none());
    fs::write(path.with_file_name("runtime.jsonl"), recording.log(&path)).unwrap();
    assert!(
        collection
            .clip_with_log(id)
            .unwrap()
            .usual_order()
            .is_some()
    );
    collection.keep_open(id, &old);
    assert!(collection.clip(id).unwrap().usual_order().is_some());
}

/// It was closed when the log arrived, and an older request opened it again.
#[test]
fn an_aligned_copy_replaces_an_open_one_without_an_alignment() {
    let directory = tempfile::tempdir().unwrap();
    let paths = ["a.h5", "b.h5", "c.h5"].map(|name| directory.path().join(name));
    for (shade, path) in (1..).zip(&paths) {
        Recording::simple(shade).write(path);
    }
    let collection = Collection::open(Sources {
        files: paths.to_vec(),
        ..Sources::default()
    });
    let collection = collection.unwrap();
    let ids: Vec<_> = collection
        .overview()
        .recordings
        .iter()
        .map(|r| r.id)
        .collect();
    collection.select(ids[1]).unwrap();
    let old = collection.clip(ids[2]).unwrap();
    let log = Recording::simple(3).log(&paths[2]);
    fs::write(directory.path().join("runtime.jsonl"), log).unwrap();
    let new = collection.clip_with_log(ids[2]).unwrap();
    assert!(new.usual_order().is_some());
    collection.keep_open(ids[2], &old);
    collection.keep_open(ids[2], &new);
    assert!(collection.clip(ids[2]).unwrap().usual_order().is_some());
}

/// Somebody can still have the positions of the earlier log.
#[test]
fn a_recording_that_another_log_aligns_differently_is_another_one() {
    let mut other = Camera::new(3, 0..10);
    (other.height, other.readout_us, other.exposure_us) = (3, 2000.0, 1000.0);
    for frame in &mut other.frames {
        frame.late_ns = 200_000;
    }
    let cameras = vec![Camera::new(1, 1..11), Camera::new(2, 1..11), other];
    let recording = Recording::new(cameras);
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("session").join("a.h5");
    fs::create_dir(path.parent().unwrap()).unwrap();
    recording.write_with_log(&path);
    let paths = ["b.h5", "c.h5"].map(|name| directory.path().join(name));
    for path in &paths {
        Recording::simple(1).write(path);
    }
    let browser = Browser::of_files(&[&path, &paths[0], &paths[1]]);
    let id = |name| browser.ids(name).remove(0);
    let old = id("a.h5");
    let samples = |id: &str| {
        let shown = browser.frame(id, 1, "timestamps")?;
        shown.picture(0).map(|picture| picture.samples)
    };
    let before = samples(&old).unwrap();
    let close = || {
        for name in ["b.h5", "c.h5"] {
            browser.select(&id(name)).unwrap();
        }
    };
    let log_path = path.with_file_name("runtime.jsonl");
    let log = fs::read_to_string(&log_path).unwrap();
    let time = log.rfind("\"sensor_readout_time_us\":2000.0").unwrap();
    let changed = log[..time].to_owned() + &log[time..].replacen("2000.0", "1999.0", 1);

    // Without a log nothing is shown, and the same one gives the same positions.
    for log in ["", &log] {
        fs::write(&log_path, log).unwrap();
        close();
        assert_eq!(samples(&old).is_ok(), !log.is_empty());
    }
    assert_eq!(samples(&old), Ok(before.clone()));

    for goes_through_nothing in [false, true] {
        let known = id("a.h5");
        let before = samples(&known).unwrap();
        if goes_through_nothing {
            fs::write(&log_path, "").unwrap();
            close();
            assert!(samples(&known).is_err());
            fs::write(&log_path, &log).unwrap();
            assert!(browser.select(&known).is_err());
        } else {
            fs::write(&log_path, &changed).unwrap();
            close();
        }
        assert!(samples(&known).is_err());
        let new = id("a.h5");
        assert_ne!(new, known);
        assert!(samples(&new).is_ok_and(|now| now != before));
    }
}

/// Another tab plays a file that nobody can open again.
#[cfg(unix)]
#[test]
fn a_request_without_images_closes_no_other_recording() {
    let directory = tempfile::tempdir().unwrap();
    let paths = ["a.h5", "b.h5", "c.h5"].map(|name| directory.path().join(name));
    for (shade, path) in (1..).zip(&paths) {
        Recording::simple(shade).write(path);
    }
    let browser = Browser::of_files(&[&paths[0], &paths[1], &paths[2]]);
    let ids = ["a.h5", "b.h5", "c.h5"].map(|name| browser.ids(name).remove(0));
    assert_eq!(shade(&browser, &ids[1]), Ok(2));
    fs::remove_file(&paths[1]).unwrap();
    assert_eq!(shade(&browser, &ids[1]), Ok(2));

    assert!(browser.frame(&ids[2], 10, "recorded").is_err());
    assert!(browser.frame(&ids[2], 1, "timestamps").is_err());
    assert_eq!(shade(&browser, &ids[1]), Ok(2));
    let fields = [("recording_id", ids[2].as_str())];
    let described = browser.json(Method::Get, "/api/recording", &fields);
    assert_eq!(described.unwrap()["recording_id"], *ids[2]);
    assert_eq!(shade(&browser, &ids[1]), Ok(2));

    // Its images would, but nobody draws them.
    let list = browser.list();
    let ask = |id: &str| {
        let collection = list["collection_id"].as_str().unwrap();
        let place = [("position", "1"), ("alignment", "recorded")];
        let fields = [[("collection_id", collection), ("recording_id", id)], place].concat();
        browser.send(Method::Get, "/api/frame", &fields)
    };
    let others = [0; 4].map(|_| ask(&ids[0]));
    assert!(others.iter().all(|response| response.status() == 200));
    assert_eq!(ask(&ids[2]).status(), 503);
    drop(others);
    assert_eq!(shade(&browser, &ids[1]), Ok(2));

    // Its images need the place.
    assert_eq!(shade(&browser, &ids[2]), Ok(3));
    assert!(shade(&browser, &ids[1]).is_err());
}

/// The deletion is the last change of the file and hides the one before.
#[cfg(unix)]
#[test]
fn a_recording_that_is_overwritten_and_then_deleted_is_not_shown_any_more() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("a.h5");
    Recording::simple(1).write(&path);
    let browser = Browser::of_files(&[&path]);
    let id = browser.ids("a.h5").remove(0);
    assert_eq!(shade(&browser, &id), Ok(1));
    overwrite(&path, 2);
    fs::remove_file(&path).unwrap();
    assert!(shade(&browser, &id).is_err());
}

/// Only its content tells that it is not the same recording under a new name.
#[cfg(unix)]
#[test]
fn a_closed_recording_that_is_overwritten_loses_its_id() {
    let directory = tempfile::tempdir().unwrap();
    let paths = ["a.h5", "b.h5", "c.h5"].map(|name| directory.path().join(name));
    for (shade, path) in (1..).zip(&paths) {
        Recording::simple(shade).write(path);
    }
    let browser = Browser::watching(directory.path());
    let ids = ["a.h5", "b.h5", "c.h5"].map(|name| browser.ids(name).remove(0));
    assert_eq!(shade(&browser, &ids[1]), Ok(2));
    assert_eq!(shade(&browser, &ids[2]), Ok(3));
    overwrite(&paths[1], 9);
    fs::rename(&paths[1], directory.path().join("d.h5")).unwrap();
    wait_until("the new name is listed", || !browser.ids("d.h5").is_empty());
    let error = shade(&browser, &ids[1]).unwrap_err();
    assert!(error.contains("replaced"), "{error}");
    let new = browser.ids("d.h5").remove(0);
    assert_ne!(new, ids[1]);
    assert_eq!(shade(&browser, &new), Ok(9));
}

#[cfg(unix)]
#[test]
fn moving_over_an_open_recording_lists_the_moved_file_once() {
    for (from, to) in [("a.h5", "b.h5"), ("b.h5", "a.h5")] {
        let directory = tempfile::tempdir().unwrap();
        let path = |name: &str| directory.path().join(name);
        Recording::simple(1).write(&path(from));
        Recording::simple(2).write(&path(to));
        let browser = Browser::watching(directory.path());
        let moved = browser.ids(from).remove(0);
        let replaced = browser.ids(to).remove(0);
        assert_eq!(shade(&browser, &moved), Ok(1));
        assert_eq!(shade(&browser, &replaced), Ok(2));

        fs::rename(path(from), path(to)).unwrap();
        wait_until("the move is noticed", || browser.ids(to).contains(&moved));
        let names = browser.names();
        assert_eq!(names.len(), 2, "{names:?}");
        assert_eq!(names.iter().filter(|(_, state)| state == "gone").count(), 1);
        assert_eq!(shade(&browser, &moved), Ok(1));
        assert_eq!(shade(&browser, &replaced), Ok(2));
    }
}

#[cfg(unix)]
#[test]
fn moving_over_a_file_that_never_opened_lists_the_recording_once() {
    let directory = tempfile::tempdir().unwrap();
    let path = |name: &str| directory.path().join(name);
    Recording::simple(1).write(&path("a.h5"));
    fs::write(path("b.h5"), "partial copy").unwrap();
    let browser = Browser::watching(directory.path());
    let moved = browser.recording()["recording_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(browser.names()[1].1, "failed");

    fs::rename(path("a.h5"), path("b.h5")).unwrap();
    wait_until("the move is noticed", || {
        browser.ids("b.h5").contains(&moved)
    });
    assert_eq!(browser.ids("b.h5"), std::slice::from_ref(&moved));
    assert_eq!(shade(&browser, &moved), Ok(1));
}

#[cfg(unix)]
#[test]
fn choosing_the_replaced_file_before_the_search_does_not_list_the_moved_file_twice() {
    let directory = tempfile::tempdir().unwrap();
    let path = |name: &str| directory.path().join(name);
    for (shade, name) in [(1, "a.h5"), (2, "b.h5"), (3, "c.h5")] {
        Recording::simple(shade).write(&path(name));
    }
    let browser = Browser::watching(directory.path());
    Recording::simple(4).write(&path("d.h5"));
    wait_until("the directory was read", || !browser.ids("d.h5").is_empty());
    let id = |name| browser.ids(name).remove(0);
    let moved = id("a.h5");
    let replaced = id("b.h5");
    // Close both recordings.
    for name in ["c.h5", "d.h5"] {
        browser.select(&id(name)).unwrap();
    }

    fs::rename(path("a.h5"), path("b.h5")).unwrap();
    assert!(browser.select(&replaced).is_err());
    wait_until("the move is noticed", || {
        browser.ids("b.h5").contains(&moved)
    });
    assert_eq!(browser.ids("b.h5"), std::slice::from_ref(&moved));
    assert_eq!(shade(&browser, &moved), Ok(1));
}

#[test]
fn deleting_the_overwritten_selection_leaves_no_default_recording() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("a.h5");
    Recording::simple(1).write(&path);
    let browser = Browser::watching(directory.path());
    let id = browser.ids("a.h5").remove(0);
    fs::write(&path, "partial copy").unwrap();
    fs::remove_file(&path).unwrap();
    // This closes the file before the search.
    assert!(shade(&browser, &id).is_err());
    wait_until("the deletion is noticed", || browser.names().is_empty());
    assert!(browser.recording().is_null());
}

#[test]
fn a_replaced_recording_keeps_its_place_in_the_list() {
    let directory = tempfile::tempdir().unwrap();
    let path = |name: &str| directory.path().join(name);
    for (shade, name) in [(1, "a.h5"), (2, "b.h5"), (3, "c.h5")] {
        Recording::simple(shade).write(&path(name));
    }
    let browser = Browser::watching(directory.path());
    let old = browser.ids("b.h5").remove(0);
    replace(&path("b.h5"), 7);
    wait_until("the replacement is listed", || {
        browser.ids("b.h5").iter().any(|id| *id != old)
    });
    let names: Vec<_> = browser
        .names()
        .into_iter()
        .filter(|(_, state)| state != "gone")
        .map(|(name, _)| name)
        .collect();
    assert_eq!(names, ["a.h5", "b.h5", "c.h5"]);
    assert_eq!(shade(&browser, browser.ids("b.h5").last().unwrap()), Ok(7));
}

#[cfg(unix)]
#[test]
fn a_new_recording_can_have_the_file_number_of_a_deleted_one() {
    reused_file_number("new.h5");
}

#[cfg(unix)]
#[test]
fn a_replacement_can_have_the_file_number_of_a_deleted_one() {
    reused_file_number("b.h5");
}

#[cfg(unix)]
fn reused_file_number(name: &str) {
    let directory = tempfile::tempdir().unwrap();
    let path = |name: &str| directory.path().join(name);
    let named = path("named.h5");
    for (shade, name) in [(1, "named.h5"), (2, "b.h5"), (3, "c.h5"), (4, "d.h5")] {
        Recording::simple(shade).write(&path(name));
    }
    let browser = Browser::open(Sources {
        files: vec![named.clone()],
        directory: Some(Directory {
            path: directory.path().into(),
            recursive: false,
        }),
        watch: true,
    })
    .unwrap();
    for other in ["c.h5", "d.h5"] {
        browser.select(&browser.ids(other)[0]).unwrap();
    }
    // Keep the inode for the next file instead of relying on the file system
    // to hand out the same number again.
    let next = path("next.incomplete.h5");
    fs::hard_link(&named, &next).unwrap();
    fs::remove_file(&named).unwrap();
    wait_until("the named file is missing", || {
        browser.names()[0].1 == "failed"
    });
    Recording::simple(5).write(&path("source"));
    fs::write(&next, fs::read(path("source")).unwrap()).unwrap();
    fs::File::options()
        .write(true)
        .open(&next)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH)
        .unwrap();
    let before = browser.ids(name);
    fs::rename(next, path(name)).unwrap();
    wait_until("the finished recording is ready", || {
        browser.ids(name) != before
            && browser
                .names()
                .contains(&(name.to_owned(), "ready".to_owned()))
    });
    let ids = browser.ids(name);
    assert_eq!(ids.len(), 1);
    assert_eq!(shade(&browser, &ids[0]), Ok(5));
}

/// Nothing but the name in the list changes, for nobody who looks at it.
#[cfg(unix)]
#[test]
fn a_renamed_recording_stays_the_same() {
    let directory = tempfile::tempdir().unwrap();
    let path = |name: &str| directory.path().join(name);
    for (shade, name) in [(1, "a.h5"), (2, "b.h5"), (3, "c.h5")] {
        Recording::simple(shade).write(&path(name));
    }
    let browser = Browser::watching(directory.path());
    let ids = ["a.h5", "b.h5", "c.h5"].map(|name| browser.ids(name).remove(0));
    let shades = || [0, 1, 2].map(|file: usize| shade(&browser, &ids[file]));
    assert_eq!(shades(), [Ok(1), Ok(2), Ok(3)]);
    browser.select(&ids[2]).unwrap();
    thread::sleep(Duration::from_millis(30));
    // One that is open and one that is not.
    fs::rename(path("c.h5"), path("renamed-c.h5")).unwrap();
    fs::rename(path("a.h5"), path("renamed-a.h5")).unwrap();
    Recording::simple(4).write(&path("a.h5"));
    wait_until("the new names are listed", || {
        ["renamed-a.h5", "renamed-c.h5"].map(|name| browser.ids(name))
            == [vec![ids[0].clone()], vec![ids[2].clone()]]
    });
    assert_eq!(browser.recording()["recording_id"], ids[2]);
    assert_eq!(shades(), [Ok(1), Ok(2), Ok(3)]);
    assert_eq!(shade(&browser, &browser.ids("a.h5")[0]), Ok(4));
    assert_eq!(browser.names().len(), 4);

    // The open one leaves the directory and comes back.
    let elsewhere = tempfile::tempdir().unwrap();
    let moved = elsewhere.path().join("c.h5");
    fs::rename(path("renamed-c.h5"), &moved).unwrap();
    let state = |browser: &Browser| {
        let names = browser.names();
        let entry = names.iter().find(|(name, _)| name == "renamed-c.h5");
        entry.unwrap().1.clone()
    };
    wait_until("the move is noticed", || state(&browser) == "gone");
    assert_eq!(shade(&browser, &ids[2]), Ok(3));
    fs::rename(&moved, path("renamed-c.h5")).unwrap();
    wait_until("it is there again", || state(&browser) == "ready");
    assert_eq!(browser.ids("renamed-c.h5"), [ids[2].clone()]);
}

/// Without watching nobody looks for the new name.
#[cfg(unix)]
#[test]
fn a_recording_that_was_moved_away_goes_on_until_it_is_closed_and_can_come_back() {
    let (directory, elsewhere) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let paths = ["a.h5", "b.h5", "c.h5"].map(|name| directory.path().join(name));
    for (shade, path) in (1..).zip(&paths) {
        Recording::simple(shade).write(path);
    }
    let browser = Browser::of_files(&[&paths[0], &paths[1], &paths[2]]);
    let ids = ["a.h5", "b.h5", "c.h5"].map(|name| browser.ids(name).remove(0));
    assert_eq!(shade(&browser, &ids[1]), Ok(2));
    let moved = elsewhere.path().join("b.h5");
    fs::rename(&paths[1], &moved).unwrap();
    assert_eq!(shade(&browser, &ids[1]), Ok(2));

    // The selected one stays open, so this closes it.
    assert_eq!(shade(&browser, &ids[2]), Ok(3));
    let error = "the file of this recording was deleted, moved or renamed";
    assert_eq!(shade(&browser, &ids[1]), Err(error.into()));
    fs::rename(&moved, &paths[1]).unwrap();
    assert_eq!(shade(&browser, &ids[1]), Ok(2));
}

/// Two files are replaced and overwritten all the time while the browser shows
/// whatever is listed.
#[test]
fn an_id_never_shows_two_recordings() {
    let directory = tempfile::tempdir().unwrap();
    let paths = ["a.h5", "b.h5"].map(|name| directory.path().join(name));
    let sources: Vec<_> = (0..30)
        .map(|shade| {
            let path = directory.path().join(format!("{shade}.source"));
            Recording::simple(shade).write(&path);
            fs::read(path).unwrap()
        })
        .collect();
    fs::write(&paths[0], &sources[0]).unwrap();
    let browser = Browser::watching(directory.path());
    let mut known: HashMap<String, u16> = HashMap::new();
    let mut read = |id: &str| {
        let sample = shade(&browser, id).ok()?;
        assert_eq!(
            *known.entry(id.to_owned()).or_insert(sample),
            sample,
            "{id}"
        );
        Some(sample)
    };

    // On a slow reader only the selected recording may still be readable
    // during the race. Check two IDs and a stale request at a known point.
    let first = browser.ids("a.h5").remove(0);
    assert_eq!(read(&first), Some(0));
    fs::write(&paths[1], &sources[27]).unwrap();
    wait_until("the second file is listed", || {
        !browser.ids("b.h5").is_empty()
    });
    let second = browser.ids("b.h5").remove(0);
    assert_eq!(read(&second), Some(27));
    fs::write(&paths[1], &sources[1][..8]).unwrap();
    assert_eq!(read(&second), None);

    thread::scope(|scope| {
        let writer = scope.spawn(|| {
            for round in 1..120 {
                let (path, content) = (&paths[round % 2], &sources[round % 30]);
                if round % 3 == 0 {
                    fs::write(path, content).unwrap();
                } else {
                    let new = path.with_extension("new");
                    fs::write(&new, content).unwrap();
                    fs::rename(new, path).unwrap();
                }
                thread::sleep(Duration::from_millis(15));
            }
        });
        loop {
            for id in [browser.ids("a.h5"), browser.ids("b.h5")].concat() {
                // Refusals are allowed while a file changes.
                let _ = read(&id);
            }
            if writer.is_finished() {
                break;
            }
        }
    });
    for (path, content) in paths.iter().zip([&sources[118 % 30], &sources[119 % 30]]) {
        assert_eq!(&fs::read(path).unwrap(), content);
    }
    wait_until("the last files are listed", || {
        let mut latest = |name| browser.ids(name).last().and_then(|id| read(id));
        (latest("a.h5"), latest("b.h5")) == (Some(28), Some(29))
    });
}

#[test]
fn a_selection_that_fails_leaves_the_old_one() {
    let directory = tempfile::tempdir().unwrap();
    let path = |name: &str| directory.path().join(name);
    Recording::simple(1).write(&path("a.h5"));
    fs::write(path("b.h5"), "no recording").unwrap();
    let browser = Browser::of_files(&[&path("a.h5"), &path("b.h5")]);
    let bad = browser.ids("b.h5").remove(0);
    let problem = browser.select(&bad).unwrap_err();
    assert_eq!(browser.recording()["label"], "a.h5");
    let list = browser.list();
    assert_eq!(list["entries"][1]["error"], problem);
    assert_eq!(
        browser.recording()["recording_id"],
        list["entries"][0]["id"]
    );

    // After a repair it can be selected under the same ID.
    Recording::simple(2).write(&path("b.h5"));
    browser.select(&bad).unwrap();
    assert_eq!(shade(&browser, &bad), Ok(2));
}

#[test]
fn many_broken_files_are_counted_and_do_not_block_the_images() {
    let directory = tempfile::tempdir().unwrap();
    Recording::simple(1).write(&directory.path().join("good.h5"));
    let browser = Browser::watching(directory.path());
    let id = browser.ids("good.h5").remove(0);
    for number in 0..1500 {
        fs::write(directory.path().join(format!("{number}.h5")), "broken").unwrap();
    }
    // A slow filesystem can keep making progress for longer than the
    // usual wait. Bound both a stalled scan and the entire test loop.
    let started = Instant::now();
    let mut progress = started;
    let mut checked = 0;
    loop {
        let start = Instant::now();
        assert_eq!(shade(&browser, &id), Ok(1));
        let latency = start.elapsed();
        assert!(latency < Duration::from_secs(2), "{latency:?}");

        let list = browser.list();
        let entries = list["entries"].as_array().unwrap();
        let failed = entries.iter().filter(|e| e["state"] == "failed").count();
        let omitted = list["omitted_failures"].as_u64().unwrap();
        let total = failed as u64 + omitted;
        let elapsed = started.elapsed();
        let stalled = progress.elapsed();
        assert!(
            elapsed < Duration::from_secs(90) && stalled < Duration::from_secs(20),
            "after {elapsed:?}, no progress for {stalled:?}, {failed} visible failures, \
             {omitted} omitted, {} entries, directory error {}",
            entries.len(),
            list["directory_error"]
        );
        if total == 1500 {
            assert_eq!(failed, 512);
            assert_eq!(omitted, 988);
            assert_eq!(entries.len(), 513);
            assert!(
                entries
                    .iter()
                    .any(|e| e["id"] == id && e["state"] == "ready")
            );
            break;
        }
        if total > checked {
            checked = total;
            progress = Instant::now();
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(unix)]
#[test]
fn a_pipe_does_not_block() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("pipe.h5");
    let made = std::process::Command::new("mkfifo")
        .arg(&path)
        .status()
        .unwrap();
    assert!(made.success());
    let sources = Sources {
        files: vec![path],
        ..Sources::default()
    };
    let error = Browser::open(sources).err().unwrap();
    assert!(error.contains("regular file"), "{error}");
}
