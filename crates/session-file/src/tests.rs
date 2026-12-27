//! Saving to real files, also while others change them.

#[path = "../tests/support/mod.rs"]
mod support;

use std::{
    fs::{self, Permissions},
    os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use cam_recorder_config::{AppliedSession, TunedValues};
use cam_recorder_model::{
    CameraName::{self, *},
    PixelFormat,
};
use support::applied;

use crate::{Export, ReloadError, SaveProblem, Saved, SessionFile};

const SESSION: &str = include_str!("../tests/data/session.toml");

/// The names in a directory, which shows files that were left behind.
fn names(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

struct Rig {
    _directory: tempfile::TempDir,
    root: PathBuf,
    path: PathBuf,
}

impl Rig {
    fn new(content: &str) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(directory.path()).unwrap();
        let path = root.join("session.toml");
        fs::write(&path, content).unwrap();
        Self {
            _directory: directory,
            root,
            path,
        }
    }

    fn file(&self) -> SessionFile {
        SessionFile::read(&self.path).unwrap()
    }

    fn content(&self) -> String {
        fs::read_to_string(&self.path).unwrap()
    }
}

/// 2023-11-14 22:13:20 UTC
fn at() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000)
}

fn save(file: &SessionFile, applied: &AppliedSession) -> Saved {
    let saved = file.save(applied, at()).unwrap();
    assert!(saved.not_synced.is_none());
    saved
}

/// Saves a change and returns the new content, which must mean the applied settings.
fn saved(content: &str, change: impl FnOnce(&mut TunedValues)) -> String {
    let rig = Rig::new(content);
    let file = rig.file();
    let applied = applied(file.session(), change);
    let saved = save(&file, &applied);
    assert_eq!(saved.file, rig.file());
    assert_eq!(
        saved.file.session().canonical_json(),
        applied.canonical_json()
    );
    assert_eq!(names(&rig.root), ["session.toml"]);
    rig.content()
}

fn gain(values: &mut TunedValues, camera: CameraName, gain_db: f64) {
    values.cameras.get_mut(&camera).unwrap().gain_db = gain_db;
}

#[test]
fn only_changed_values_are_written() {
    let content = saved(SESSION, |values| {
        for camera in values.cameras.values_mut() {
            camera.readout_region = [32, 32, 640, 600];
        }
        gain(values, Camera1, 7.25);
        values
            .cameras
            .get_mut(&Camera4)
            .unwrap()
            .orientation_degrees = 90;
    });
    let expected = SESSION
        .replace(
            "# rig in",
            "# last edited: 2023-11-14T22:13:20+00:00\n# rig in",
        )
        .replace("16, 32, # corner", "32, 32, # corner")
        .replace("    800, 600,", "    640, 600,")
        .replace("\"6 dB\"", "7.25")
        .replace(
            "hardware_id = \"cam-back\"\n",
            "hardware_id = \"cam-back\"\norientation_degrees = 90\n",
        );
    assert_eq!(content, expected);
}

#[test]
fn a_shared_value_moves_to_the_common_table_as_it_was_written() {
    let content = saved(SESSION, |values| {
        for camera in [Camera2, Camera4] {
            gain(values, camera, 6.0);
        }
    });
    assert!(content.contains(
        "  # the lens of this one is dark\n  # gain_db = \"6 dB\" was here # measured\n\n[camera2]"
    ));
    assert!(content.contains("\"2.5 ms\" # bright enough\ngain_db = \"6 dB\"\n\n  [camera1]"));
}

/// The common table and three cameras, each with these lines.
fn with_tables(tables: [&str; 3]) -> String {
    let [common, first, second] = tables;
    format!(
        "schema_version = 2
[hardware]
board_serial = \"b\"
frame_rate_hz = 50
pulse_width_us = 5
[camera]
roi = [0, 0, 64, 32]
{common}[camera1]
hardware_id = \"cam-left\"
{first}[camera2]
hardware_id = \"cam-right\"
{second}[recording]
directory = \"/srv\"
pre_trigger_frames = 1
post_trigger_frames = 1
"
    )
}

/// Saves another gain of a camera and returns the content without the first line, which
/// has the time.
fn with_gain(content: &str, camera: CameraName, gain_db: f64) -> String {
    let content = saved(content, |values| gain(values, camera, gain_db));
    content.split_once('\n').unwrap().1.to_owned()
}

#[test]
fn a_value_that_nobody_changed_stays_where_and_how_it_is() {
    // Both cameras have the same exposure, which could be a common one.
    let exposure = "exposure_time_us = \"2 ms\" # left lamp, measured 12 May\n";
    let left = format!("{exposure}gain_db = 1\n");
    let before = with_tables(["", &left, exposure]);
    let expected = before.replace("gain_db = 1\n", "gain_db = 3.5\n");
    assert_eq!(with_gain(&before, Camera1, 3.5), expected);

    // Only half of the cameras use the common exposure, and one gamma is the default.
    let common = "exposure_time_us = \"4 ms\"\n";
    let right = "exposure_time_us = \"5 ms\"\ngamma = 0.5\ngain_db = 1\n";
    let before = with_tables([common, "", right]);
    let expected = before.replace("gain_db = 1\n", "gain_db = 3.5\n");
    assert_eq!(with_gain(&before, Camera2, 3.5), expected);
}

#[test]
fn a_default_is_not_written_for_the_other_cameras() {
    let before = with_tables(["", "", ""]);
    let right = "hardware_id = \"cam-right\"\n";
    let expected = before.replace(right, &format!("{right}gain_db = 3.5\n"));
    assert_eq!(with_gain(&before, Camera2, 3.5), expected);
}

#[test]
fn a_comment_of_a_value_that_moves_still_says_what_it_is_about() {
    // The common value goes to the only camera that still has it, with its unit.
    let before = with_tables(["gain_db = \"6 dB\" # both lamps\ngamma = 1\n", "", ""]);
    let after = with_gain(&before, Camera2, 3.5);
    let common = "# gain_db = \"6 dB\" was here # both lamps\ngamma = 1\n";
    let expected = with_tables([common, "gain_db = \"6 dB\"\n", "gain_db = 3.5\n"]);
    assert_eq!(after, expected);
    // The note is none for the value below it, which moves without one.
    let after_gamma = saved(&after, |values| {
        values.cameras.get_mut(&Camera2).unwrap().gamma = 0.5;
    });
    assert!(after_gamma.contains("was here # both lamps\n[camera1]"));

    // Without a comment nothing stays, and an older note does not become another one.
    let after = with_gain(&after, Camera2, 6.0);
    let common = "# gain_db = \"6 dB\" was here # both lamps\ngamma = 1\ngain_db = \"6 dB\"\n";
    assert_eq!(after, with_tables([common, "", ""]));

    // A comment above a value would seem to belong to the next one.
    let above = "# weak lamp\ngain_db = 6\nexposure_time_us = 900\n";
    let after = with_gain(&with_tables(["", above, "gain_db = 1\n"]), Camera2, 6.0);
    let above = "# weak lamp\n# gain_db = 6 was here\nexposure_time_us = 900\n";
    assert_eq!(after, with_tables(["gain_db = 6\n", above, ""]));
}

#[test]
fn a_value_without_a_majority_is_written_for_every_camera() {
    let region = |camera: &str, x: i64| {
        format!("hardware_id = \"cam-{camera}\"\nroi = [{x}, 32, 800, 600]\n")
    };
    let content = saved(SESSION, |values| {
        for (x, camera) in [48, 64, 80].into_iter().zip(values.cameras.values_mut()) {
            camera.readout_region[0] = x;
        }
    });
    // The comment inside of the region that went away is still there.
    assert!(
        content
            .contains("[camera]\n# roi = [16, 32, 800, 600] was here # corner\nexposure_time_us")
    );
    assert!(content.contains("gain_db = \"6 dB\" # measured\n  roi = [48, 32, 800, 600]\n"));
    assert!(content.contains(&region("right", 64)));
    assert!(content.contains(&region("back", 80)));
}

#[test]
fn a_tie_is_no_majority() {
    let four = SESSION.to_owned() + "\n[camera3]\nhardware_id = \"cam-top\"\n";
    let with_gains = |gains: [f64; 4]| {
        saved(&four, |values| {
            for (camera, gain_db) in CameraName::ALL.into_iter().zip(gains) {
                gain(values, camera, gain_db);
            }
        })
    };
    let tie = with_gains([1.0, 1.0, 2.0, 2.0]);
    assert_eq!(tie.matches("gain_db = ").count(), 4);
    let majority = with_gains([1.0, 1.0, 1.0, 2.0]);
    assert_eq!(majority.matches("\ngain_db = ").count(), 2);
    assert!(!majority.contains("\n  gain_db = "));
    assert!(majority.contains("bright enough\ngain_db = 1.0\n"));
    assert!(majority.contains("\"cam-back\"\ngain_db = 2.0\n"));
}

#[test]
fn windows_keep_their_frames_at_another_rate() {
    let content = saved(SESSION, |values| values.frame_rate_hz = 62.5);
    assert!(content.contains("frame_rate_hz = 62.5\n"));
    // 0.32 s would be 20 frames now.
    assert!(content.contains("pre_trigger_frames = 40\n"));
    assert!(content.contains("post_trigger_frames = \"85 frames\"\n"));
}

#[test]
fn values_that_the_hardware_rounded_are_saved_as_they_are() {
    let rig = Rig::new(SESSION);
    let file = rig.file();
    let requested = applied(file.session(), |_| ());
    let mut readback = cam_recorder_config::Readback {
        frame_rate_hz: 125.00001,
        pulse_width_us: 12.008,
        cameras: Default::default(),
    };
    for camera in requested.settings().cameras.values() {
        let mut settings = camera.settings.clone();
        settings.exposure_time_us = 2499.5;
        let pixel_format = PixelFormat::Mono8;
        readback.cameras.insert(
            camera.hardware_id.clone(),
            cam_recorder_config::CameraReadback {
                pixel_format,
                settings,
            },
        );
    }
    let applied = file.session().applied(&readback).unwrap();
    save(&file, &applied);
    assert_eq!(
        rig.file().session().canonical_json(),
        applied.canonical_json()
    );
    assert!(rig.content().contains("pulse_width_us = 12.008\n"));
}

#[test]
fn other_ways_to_write_tables_are_kept() {
    let content = "\
camera1.hardware_id = 'cam-left'
camera1.\"gain_db\" = 3
camera2 = { hardware_id = \"cam-right\", gamma = 0.5 }
hardware = { board_serial = \"b\", frame_rate_hz = 50, pulse_width_us = 5 }
schema_version = 2
camera = { }
camera3 = { hardware_id = \"cam-top\", roi = [0, 0, 64, 32] }
camera1.roi = [0, 0, 64, 32]

[recording]
directory = \"/srv\"
pre_trigger_frames = 1
post_trigger_frames = 1";
    let content = content.replace("gamma = 0.5", "gamma = 0.5, roi = [0, 0, 64, 32]");
    let content = saved(&content, |values| {
        values.frame_rate_hz = 40.0;
        values.pixel_format = PixelFormat::Mono12;
        for camera in values.cameras.values_mut() {
            camera.gain_db = 2.0;
        }
        values.cameras.get_mut(&Camera1).unwrap().exposure_time_us = 700.0;
        values.cameras.get_mut(&Camera3).unwrap().black_level = -1.5;
    });
    for expected in [
        "camera1.hardware_id = 'cam-left'\ncamera2 = {",
        "gamma = 0.5, roi = [0, 0, 64, 32] }\n",
        "frame_rate_hz = 40.0, pulse_width_us = 5 }\n",
        "roi = [0, 0, 64, 32], black_level = -1.5 }\n",
        "camera1.exposure_time_us = 700.0\n",
        "gain_db = 2.0",
        "pixel_format = \"Mono12\"",
    ] {
        assert!(content.contains(expected), "{expected}\n---\n{content}");
    }
}

#[test]
fn a_common_table_is_added_where_none_is() {
    let content = "\
[hardware]\r
board_serial = \"b\"\r
frame_rate_hz = 50\r
pulse_width_us = 5\r
[camera1]\r
hardware_id = \"cam-left\"\r
roi = [0, 0, 64, 32]\r
[camera2]\r
hardware_id = \"cam-right\"\r
roi = [0, 0, 64, 32]\r
[recording]\r
directory = \"/srv\"\r
pre_trigger_frames = 1\r
post_trigger_frames = 1";
    let content = format!("schema_version = 2\r\n{content}");
    let content = saved(&content, |values| {
        for camera in values.cameras.values_mut() {
            camera.gain_db = 2.0;
            camera.gamma = 0.75;
        }
    });
    let left = "[camera1]\r\nhardware_id = \"cam-left\"\r\nroi = [0, 0, 64, 32]\r\n[camera2]";
    assert!(content.contains(left));
    assert!(
        content.ends_with(
            "post_trigger_frames = 1\r\n\r\n[camera]\r\ngain_db = 2.0\r\ngamma = 0.75\r\n"
        ),
        "{content}"
    );
    assert_eq!(
        content.matches('\n').count(),
        content.matches("\r\n").count()
    );
}

#[test]
fn only_the_note_of_an_earlier_save_is_replaced() {
    let new = "# last edited: 2023-11-14T22:13:20+00:00";
    for old in ["2023-11-13T01:02:03+00:00", "2020-02-29T23:59:59-05:30"] {
        let old = SESSION.replace("[camera2]", &format!("# last edited: {old}\n[camera2]"));
        let content = saved(&old, |values| gain(values, Camera4, 1.0));
        assert!(content.starts_with("# rig"));
        assert_eq!(content.matches("# last edited: ").count(), 1);
        assert!(content.contains(&format!("{new}\n[camera2]")));
    }
    // Remarks of somebody stay, also one behind a value.
    for remark in [
        "# last edited: by Jo, swapped the lens of camera2\n[camera2]",
        "# last edited: 2023-11-13\n[camera2]",
        "# last edited: 2023-11-13T01:02:03+00:00 by Jo\n[camera2]",
        "[camera2] # last edited: 2023-11-13T01:02:03+00:00",
    ] {
        let old = SESSION.replace("[camera2]", remark);
        let content = saved(&old, |values| gain(values, Camera4, 1.0));
        assert!(content.starts_with(&format!("{new}\n# rig")), "{content}");
        assert!(content.contains(remark), "{content}");
    }
}

#[test]
fn nothing_is_written_without_a_change() {
    let rig = Rig::new(SESSION);
    let file = rig.file();
    let before = fs::metadata(&rig.path).unwrap().ino();
    let saved = save(&file, &applied(file.session(), |_| ()));
    assert_eq!(saved.file, file);
    assert_eq!(fs::metadata(&rig.path).unwrap().ino(), before);
    assert_eq!(rig.content(), SESSION);
}

/// Saves while `change` happens at once or just before the file is replaced, and
/// expects that nothing else happens.
fn refused(change: impl Fn(&Rig)) -> SaveProblem {
    let mut problems = Vec::new();
    for late in [false, true] {
        let rig = Rig::new(SESSION);
        let file = rig.file();
        let applied = applied(file.session(), |values| gain(values, Camera2, 4.5));
        if !late {
            change(&rig);
        }
        let error = file
            .save_then(&applied, at(), || {
                if late {
                    change(&rig);
                }
            })
            .unwrap_err();
        let left: Vec<_> = names(&rig.root)
            .into_iter()
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert_eq!(left, [""; 0]);
        // Reading a pipe would wait.
        let is_file = fs::metadata(&rig.path).is_ok_and(|now| now.is_file());
        let content = if is_file {
            rig.content()
        } else {
            String::new()
        };
        assert!(!content.contains("4.5"), "{content}");
        assert!(error.to_string().starts_with(rig.path.to_str().unwrap()));
        problems.push(error.problem);
    }
    let late = problems.pop().unwrap();
    assert_eq!(
        std::mem::discriminant(&late),
        std::mem::discriminant(&problems[0])
    );
    late
}

#[test]
fn a_file_that_changed_since_it_was_read_is_not_replaced() {
    let changed = |change: fn(&Rig)| {
        let problem = refused(change);
        assert!(matches!(problem, SaveProblem::Changed), "{problem:?}");
    };
    changed(|rig| fs::write(&rig.path, SESSION.replace("12", "13")).unwrap());
    changed(|rig| fs::write(&rig.path, "").unwrap());
    changed(|rig| {
        let other = rig.root.join("other");
        fs::write(&other, SESSION.replace("cold", "warm")).unwrap();
        fs::rename(other, &rig.path).unwrap();
    });
    // The path leads to the same content, but in a file with another name.
    changed(|rig| {
        fs::rename(&rig.path, rig.root.join("moved")).unwrap();
        symlink("moved", &rig.path).unwrap();
    });
    changed(|rig| {
        fs::remove_file(&rig.path).unwrap();
        fs::create_dir(&rig.path).unwrap();
    });
}

#[test]
fn a_pipe_in_place_of_the_file_does_not_hold_up_a_save() {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let problem = refused(|rig| {
            fs::remove_file(&rig.path).unwrap();
            let mode = rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR;
            rustix::fs::mkfifoat(rustix::fs::CWD, &rig.path, mode).unwrap();
        });
        sender.send(problem).unwrap();
    });
    let problem = receiver.recv_timeout(Duration::from_secs(20)).unwrap();
    assert!(matches!(problem, SaveProblem::Changed), "{problem:?}");
}

#[test]
fn a_file_that_would_not_give_the_applied_settings_is_not_written() {
    let rig = Rig::new(SESSION);
    let other = Rig::new(&SESSION.replace("cam-back", "cam-front"));
    let applied = applied(other.file().session(), |values| gain(values, Camera2, 4.5));
    let problem = rig.file().save(&applied, at()).unwrap_err().problem;
    assert!(matches!(problem, SaveProblem::Differs), "{problem:?}");
    assert_eq!(rig.content(), SESSION);
    assert_eq!(names(&rig.root), ["session.toml"]);
}

#[test]
fn a_new_file_that_cannot_be_read_again_is_named_as_the_reason() {
    let rig = Rig::new(SESSION);
    // This one was opened only for writing.
    let mut file = fs::File::create(rig.root.join("new")).unwrap();
    let problem = crate::save::read_again(&mut file).unwrap_err();
    assert!(matches!(problem, SaveProblem::ReadAgain(_)), "{problem:?}");
}

#[test]
fn a_link_to_the_recording_directory_can_lead_elsewhere_after_the_start() {
    let rig = Rig::new(SESSION);
    let link = rig.root.join("recordings");
    for directory in ["first", "second"] {
        fs::create_dir(rig.root.join(directory)).unwrap();
    }
    symlink("first", &link).unwrap();
    let file = rig.file();
    fs::remove_file(&link).unwrap();
    symlink("second", &link).unwrap();

    let saved = save(
        &file,
        &applied(file.session(), |values| gain(values, Camera2, 4.5)),
    );
    // The running session still records to the first one, and a new one will not.
    assert!(rig.content().contains("gain_db = 4.5"));
    assert!(rig.content().contains("directory = \"recordings\"\n"));
    let reloaded = saved.file.reload().unwrap();
    for file in [&saved.file, &reloaded] {
        assert_eq!(file.session().directory(), rig.root.join("first"));
    }
    assert_eq!(rig.file().session().directory(), rig.root.join("second"));

    fs::write(&rig.path, SESSION.replace("\"recordings\"", "\"second\"")).unwrap();
    let error = saved.file.reload().unwrap_err();
    assert!(error.to_string().contains("recording.directory"), "{error}");
}

#[test]
fn a_file_that_is_gone_does_not_come_back() {
    let problem = refused(|rig| fs::remove_file(&rig.path).unwrap());
    assert!(matches!(problem, SaveProblem::Gone), "{problem:?}");
}

#[test]
fn an_external_change_can_be_saved_after_a_reload() {
    let rig = Rig::new(SESSION);
    let file = rig.file();
    let change = |values: &mut TunedValues| gain(values, Camera2, 4.5);
    let edited = SESSION
        .replace("cold room", "warm room")
        .replace("2.5 ms", "2 ms");
    fs::write(&rig.path, &edited).unwrap();
    assert!(file.save(&applied(file.session(), change), at()).is_err());
    assert_eq!(rig.content(), edited);

    let file = file.reload().unwrap();
    save(&file, &applied(file.session(), change));
    assert!(rig.content().contains("warm room"));
    assert!(rig.content().contains("\"2 ms\" # bright enough"));
    assert!(rig.content().contains("gain_db = 4.5"));
}

#[test]
fn a_reload_refuses_what_a_running_session_cannot_change() {
    let rig = Rig::new(SESSION);
    let file = rig.file();
    let reload = |content: String| {
        fs::write(&rig.path, content).unwrap();
        file.reload()
    };
    let fixed = |from: &str, to: &str| match reload(SESSION.replace(from, to)) {
        Err(ReloadError::FixedSettings(keys)) => keys,
        other => panic!("{to}: {other:?}"),
    };
    assert_eq!(
        fixed("\"recordings\"", "\"elsewhere\""),
        ["recording.directory"]
    );
    assert_eq!(fixed("cam-back", "cam-front"), ["camera4.hardware_id"]);
    assert_eq!(fixed("us = 12", "us = 13"), ["hardware.pulse_width_us"]);
    assert_eq!(fixed("[camera4]", "[camera3]").len(), 2);
    for (line, key) in [
        ("[preview]\nport = 9123\n[recording]", "preview.port"),
        (
            "[recording]\nrecording_capacity = 2",
            "recording.recording_capacity",
        ),
        ("[recording]\nfilename = \"take\"", "recording.filename"),
        (
            "[recording]\nauto_recovery = false",
            "recording.auto_recovery",
        ),
    ] {
        assert_eq!(fixed("[recording]", line), [key]);
    }
    let workers = "[recording]\nrecording_capacity = 2\nwriter_workers = 2";
    assert!(fixed("[recording]", workers).contains(&"recording.writer_workers".into()));
    assert!(matches!(
        reload(SESSION.replace("125 fps", "125 rpm")),
        Err(ReloadError::Load(_))
    ));

    let tuned = SESSION
        .replace("125 fps", "100 fps")
        .replace("6 dB", "1 dB")
        .replace("[camera]", "[camera]\npixel_format = \"Mono10\"");
    let session = reload(tuned).unwrap().session().clone();
    assert_eq!(session.tuned_values().frame_rate_hz, 100.0);
    assert_eq!(session.tuned_values().pre_trigger_frames, 32);
    assert_eq!(session.tuned_values().pixel_format, PixelFormat::Mono10);
}

#[test]
fn links_lead_to_the_new_content_and_a_second_name_keeps_the_old_one() {
    let rig = Rig::new(SESSION);
    let link = rig.root.join("current.toml");
    let second = rig.root.join("second.toml");
    symlink("session.toml", &link).unwrap();
    fs::hard_link(&rig.path, &second).unwrap();
    let file = SessionFile::read(&link).unwrap();
    save(
        &file,
        &applied(file.session(), |values| gain(values, Camera2, 4.5)),
    );
    assert_eq!(fs::read_link(&link).unwrap(), PathBuf::from("session.toml"));
    assert!(fs::read_to_string(&link).unwrap().contains("4.5"));
    assert_eq!(fs::read_to_string(&second).unwrap(), SESSION);
}

#[test]
fn a_reload_notices_that_the_link_leads_to_another_file() {
    let rig = Rig::new(SESSION);
    let link = rig.root.join("current.toml");
    symlink("session.toml", &link).unwrap();
    let file = SessionFile::read(&link).unwrap();
    let saved = save(
        &file,
        &applied(file.session(), |values| gain(values, Camera2, 4.5)),
    );
    saved.file.reload().unwrap();

    fs::remove_file(&link).unwrap();
    symlink("other.toml", &link).unwrap();
    // A link that leads nowhere is no reason to read the old file either.
    let missing = saved.file.reload().unwrap_err();
    assert!(matches!(missing, ReloadError::Load(_)), "{missing:?}");
    for other in [SESSION, "no session"] {
        fs::write(rig.root.join("other.toml"), other).unwrap();
        for file in [&file, &saved.file] {
            match file.reload() {
                Err(ReloadError::OtherFile(path)) => assert_eq!(path, rig.root.join("other.toml")),
                other => panic!("{other:?}"),
            }
        }
    }
}

#[test]
fn a_file_that_needs_no_change_can_be_read_only() {
    let rig = Rig::new(SESSION);
    let file = rig.file();
    fs::set_permissions(&rig.path, Permissions::from_mode(0o444)).unwrap();
    save(&file, &applied(file.session(), |_| ()));
    fs::write(rig.root.join("new"), SESSION.replace("cold", "warm")).unwrap();
    fs::rename(rig.root.join("new"), &rig.path).unwrap();
    let error = file.save(&applied(file.session(), |_| ()), at());
    assert!(matches!(error.unwrap_err().problem, SaveProblem::Changed));
}

/// Saves while `change` happens just before the file is replaced.
fn changed_late(prepare: impl Fn(&Rig), change: impl Fn(&Rig)) {
    let rig = Rig::new(SESSION);
    prepare(&rig);
    let file = rig.file();
    let applied = applied(file.session(), |values| gain(values, Camera2, 4.5));
    let result = file.save_then(&applied, at(), || change(&rig));
    let problem = result.unwrap_err().problem;
    assert!(matches!(problem, SaveProblem::Changed), "{problem:?}");
    assert_eq!(rig.content(), SESSION);
}

#[test]
fn rights_that_change_during_a_save_are_not_undone() {
    changed_late(
        |_| (),
        |rig| fs::set_permissions(&rig.path, Permissions::from_mode(0o600)).unwrap(),
    );
}

#[test]
fn the_group_is_kept() {
    let rig = Rig::new(SESSION);
    let own = fs::metadata(&rig.path).unwrap().gid();
    let groups = rustix::process::getgroups().unwrap();
    // Without a second group, nobody but root can test this.
    let Some(other) = groups
        .iter()
        .map(|group| group.as_raw())
        .find(|id| *id != own)
    else {
        return;
    };
    std::os::unix::fs::chown(&rig.path, None, Some(other)).unwrap();
    let file = rig.file();
    save(
        &file,
        &applied(file.session(), |values| gain(values, Camera2, 4.5)),
    );
    assert_eq!(fs::metadata(&rig.path).unwrap().gid(), other);
}

#[test]
fn rights_are_kept_and_respected() {
    for mode in [0o640, 0o664, 0o600] {
        let rig = Rig::new(SESSION);
        fs::set_permissions(&rig.path, Permissions::from_mode(mode)).unwrap();
        let file = rig.file();
        save(
            &file,
            &applied(file.session(), |values| gain(values, Camera2, 4.5)),
        );
        assert_eq!(fs::metadata(&rig.path).unwrap().mode() & 0o7777, mode);
    }
    let read_only = refused(|rig| {
        fs::set_permissions(&rig.path, Permissions::from_mode(0o444)).unwrap();
    });
    assert!(matches!(read_only, SaveProblem::ReadOnly), "{read_only:?}");
}

/// An access list that gives the user 4321 these rights, as Linux stores it.
fn access_list(rights: u16) -> Vec<u8> {
    let entries: [(u16, u16, u32); 5] = [
        (0x01, 6, u32::MAX),
        (0x02, rights, 4321),
        (0x04, 0, u32::MAX),
        (0x10, 4, u32::MAX),
        (0x20, 0, u32::MAX),
    ];
    let mut list = 2_u32.to_le_bytes().to_vec();
    for (tag, rights, id) in entries {
        list.extend(tag.to_le_bytes());
        list.extend(rights.to_le_bytes());
        list.extend(id.to_le_bytes());
    }
    list
}

#[test]
fn further_users_have_the_same_rights_as_before() {
    use rustix::fs::{XattrFlags, getxattr, setxattr};
    let access = "system.posix_acl_access";
    let set = |path: &Path, name| setxattr(path, name, &access_list(4), XattrFlags::empty());
    let listed = |path: &Path| {
        let mut list = [0; 256];
        getxattr(path, access, &mut list).is_ok_and(|length| list[..length] == access_list(4))
    };
    let save_one = |rig: &Rig| {
        let file = rig.file();
        save(
            &file,
            &applied(file.session(), |values| gain(values, Camera2, 4.5)),
        );
    };

    let shared = Rig::new(SESSION);
    if set(&shared.path, access) == Err(rustix::io::Errno::NOTSUP) {
        return;
    }
    save_one(&shared);
    assert!(listed(&shared.path));

    // The directory gives such a list to every new file, but this one had none.
    let private = Rig::new(SESSION);
    fs::set_permissions(&private.path, Permissions::from_mode(0o640)).unwrap();
    set(&private.root, "system.posix_acl_default").unwrap();
    save_one(&private);
    assert!(!listed(&private.path));
    assert_eq!(fs::metadata(&private.path).unwrap().mode() & 0o7777, 0o640);

    // Another program takes the right away again. The mode stays the same.
    changed_late(
        |rig| set(&rig.path, access).unwrap(),
        |rig| setxattr(&rig.path, access, &access_list(0), XattrFlags::empty()).unwrap(),
    );
}

#[test]
fn notes_in_attributes_are_kept() {
    use rustix::fs::{XattrFlags, getxattr, setxattr};
    let set = |rig: &Rig, value: &str| {
        setxattr(
            &rig.path,
            "user.note",
            value.as_bytes(),
            XattrFlags::empty(),
        )
    };
    let rig = Rig::new(SESSION);
    if set(&rig, "left rig") == Err(rustix::io::Errno::NOTSUP) {
        return;
    }
    let file = rig.file();
    save(
        &file,
        &applied(file.session(), |values| gain(values, Camera2, 4.5)),
    );
    let mut note = [0; 64];
    let length = getxattr(&rig.path, "user.note", &mut note).unwrap();
    assert_eq!(&note[..length], b"left rig");
    changed_late(
        |rig| set(rig, "left rig").unwrap(),
        |rig| set(rig, "right rig").unwrap(),
    );
}

#[test]
fn an_export_is_a_complete_file_with_the_applied_settings() {
    let rig = Rig::new(SESSION);
    let file = rig.file();
    let applied = applied(file.session(), |values| gain(values, Camera4, 9.0));
    let export = Export::new(&applied);
    assert_eq!(export.file_name, "tuned-session.toml");
    let elsewhere = tempfile::tempdir().unwrap();
    let path = elsewhere.path().join(export.file_name);
    fs::write(&path, export.content).unwrap();
    let read = SessionFile::read(&path).unwrap();
    assert_eq!(read.session().canonical_json(), applied.canonical_json());
    assert_eq!(rig.content(), SESSION);
}
