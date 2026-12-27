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

impl SessionFile {
    /// Saves and runs `change` just before the last look at the old file.
    fn save_then(
        &self,
        applied: &AppliedSession,
        at: SystemTime,
        change: impl FnOnce(),
    ) -> Result<Saved, crate::SaveError> {
        self.save_with(applied, at, fs::File::sync_all, change, |new, path| {
            fs::rename(new, path)
        })
    }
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
            camera.readout_region = [32.0, 32.0, 640.0, 600.0];
        }
        gain(values, Camera1, 7.25);
        values
            .cameras
            .get_mut(&Camera4)
            .unwrap()
            .orientation_degrees = 90.0;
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

    // The time of the last save is no remark about the value below it.
    let dotted = with_tables(["", "", "gain_db = 1\n"]).replace(
        "[hardware]\n",
        "camera4.hardware_id = \"cam-back\"
# last edited: 2023-11-13T01:02:03+00:00
camera4.gain_db = 6
camera4.gamma = 1
[hardware]
",
    );
    let after = saved(&dotted.replace("gain_db = 1", "gain_db = 6"), |values| {
        gain(values, Camera1, 6.0);
    });
    let edited = "# last edited: 2023-11-14T22:13:20+00:00\ncamera4.gamma = 1\n";
    assert!(after.contains(edited), "{after}");
}

#[test]
fn comments_inside_an_unused_default_stay_in_order() {
    // When every camera overrides it, even a table is accepted as a default.
    let own = "gain_db = 1\n";
    for default in [
        "{ old = [1, # first\n 2, # second\n] }",
        "[1, # first\n 2, # second\n]",
    ] {
        let line = format!("gain_db = {default}");
        let before = with_tables([&format!("{line}\n"), own, "gain_db = 2\n"]);
        let inline = before
            .replace(&format!("[camera]\nroi = [0, 0, 64, 32]\n{line}\n"), "")
            .replace(
                "[hardware]",
                &format!("camera = {{ {line}, roi = [0, 0, 64, 32] }}\n[hardware]"),
            );
        for text in [before, inline] {
            for gain in [1.0, 3.0] {
                let after = with_gain(&text, Camera2, gain);
                let (_, rest) = after
                    .split_once("# first")
                    .unwrap_or_else(|| panic!("{after}"));
                assert!(rest.contains("# second"), "{after}");
                for note in ["# first", "# second"] {
                    assert_eq!(after.matches(note).count(), 1);
                }
            }
        }
    }
}

#[test]
fn a_changed_setting_is_arranged_again_for_all_cameras() {
    let three = |common: &str, gains: [&str; 3]| {
        let [left, right, back] = gains;
        with_tables([
            common,
            left,
            &format!("{right}[camera4]\nhardware_id = \"cam-back\"\n{back}"),
        ])
    };
    // Two cameras share a value now, so it becomes the common one.
    let own = "gain_db = \"1 dB\"";
    let gains = [
        &format!("{own} # A\n"),
        &format!("{own} # B\n"),
        &format!("{own} # C\n"),
    ];
    let after = with_gain(&three("", gains.map(String::as_str)), Camera1, 2.0);
    let note = |name| format!("# {own} was here # {name}\n");
    let expected = ["gain_db = 2.0 # A\n", &note("B"), &note("C")];
    assert_eq!(after, three(&format!("{own}\n"), expected));

    // The comment stays with the value that it was written for.
    let after = saved(&three("gain_db = 6 # lamps\n", [""; 3]), |values| {
        gain(values, Camera2, 1.0);
        gain(values, Camera4, 1.0);
    });
    let common = "# gain_db = 6 was here # lamps\ngain_db = 1.0\n";
    let expected = three(common, ["gain_db = 6\n", "", ""]);
    assert_eq!(after.split_once('\n').unwrap().1, expected);

    // It stays in its line if no camera keeps the old value.
    let after = saved(&three("gain_db = 6 # lamps\n", [""; 3]), |values| {
        for camera in values.cameras.values_mut() {
            camera.gain_db = 1.0;
        }
    });
    assert_eq!(
        after.split_once('\n').unwrap().1,
        three("gain_db = 1.0 # lamps\n", [""; 3])
    );
}

#[test]
fn a_value_without_a_majority_is_written_for_every_camera() {
    let region = |camera: &str, x: i64| {
        format!("hardware_id = \"cam-{camera}\"\nroi = [{x}, 32, 800, 600]\n")
    };
    let content = saved(SESSION, |values| {
        for (x, camera) in [48.0, 64.0, 80.0]
            .into_iter()
            .zip(values.cameras.values_mut())
        {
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

#[test]
fn the_noise_of_the_rate_cannot_break_the_next_recording() {
    // With exactly 125 Hz an exposure of 8000 us would be as long as the period.
    let rig = Rig::new(SESSION);
    let file = rig.file();
    let slower = 124.999_999_95;
    let applied = |file: &SessionFile, exposure_time_us: f64| {
        applied(file.session(), |values| {
            values.frame_rate_hz = slower;
            for camera in values.cameras.values_mut() {
                camera.exposure_time_us = exposure_time_us;
            }
        })
    };
    let errors = |file: &SessionFile| file.session().settings().timing_errors().len();
    let limit = applied(&file, 8000.0);
    assert!(limit.settings().timing_errors().is_empty());
    let saved = save(&file, &limit).file;
    assert_eq!(errors(&rig.file()), 0);
    assert!(rig.content().contains("frame_rate_hz = 124.99999995\n"));
    // As with every new rate, a duration becomes a number of frames.
    assert!(rig.content().contains("pre_trigger_frames = 40\n"));
    assert!(saved.has(&limit));

    // A file with everything but the rate does not have the settings yet.
    let same = SESSION.replace("\"2.5 ms\"", "8000");
    fs::write(&rig.path, same).unwrap();
    let file = rig.file();
    assert_eq!(errors(&file), 3);
    assert!(!file.has(&limit));
    save(&file, &limit);
    assert_eq!(errors(&rig.file()), 0);

    // Without a limit in the way, the rate stays as it was written.
    let rig = Rig::new(SESSION);
    let file = rig.file();
    save(&file, &applied(&file, 7999.999));
    assert!(rig.content().contains("\"125 fps\""));
    assert_eq!(errors(&rig.file()), 0);
}

#[test]
fn whether_a_file_has_the_settings_is_what_a_save_does() {
    type Change = fn(&mut cam_recorder_config::Readback);
    let content = SESSION.replace("\"125 fps\"", "59.94");
    let applied = |file: &SessionFile, change: Change| {
        let same = applied(file.session(), |_| ());
        let cameras = same.settings().cameras.values().map(|camera| {
            let settings = camera.settings.clone();
            let pixel_format = same.settings().pixel_format;
            let camera_readback = cam_recorder_config::CameraReadback {
                pixel_format,
                settings,
            };
            (camera.hardware_id.clone(), camera_readback)
        });
        let mut readback = cam_recorder_config::Readback {
            frame_rate_hz: 59.94,
            pulse_width_us: 12.0,
            cameras: cameras.collect(),
        };
        change(&mut readback);
        file.session().applied(&readback).unwrap()
    };
    let changes: [(Change, bool); 4] = [
        (|_| (), true),
        // The board calculates with binary numbers.
        (|back| back.frame_rate_hz = 59.939_999_999_999_976, true),
        (|back| back.frame_rate_hz = 59.9401, false),
        (|back| back.pulse_width_us = 12.008, false),
    ];
    for (change, has) in changes {
        let rig = Rig::new(&content);
        let file = rig.file();
        let applied = applied(&file, change);
        assert_eq!(file.has(&applied), has);
        let saved = save(&file, &applied);
        assert_eq!(rig.content() == content, has);
        assert!(saved.file.has(&applied) && rig.file().has(&applied));
    }

    // The rate keeps its text if something else changed.
    let rig = Rig::new(&content);
    let file = rig.file();
    let applied = applied(&file, |back| {
        back.frame_rate_hz = 59.939_999_999_999_976;
        back.cameras.get_mut("cam-back").unwrap().settings.gain_db = 2.0;
    });
    save(&file, &applied);
    assert!(rig.content().contains("frame_rate_hz = 59.94\n"));
    assert!(rig.content().contains("pre_trigger_frames = \"0.32 s\"\n"));
    assert!(rig.content().contains("gain_db = 2.0\n"));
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
        assert!(!problem.is_file_as_known());
    };
    changed(|rig| fs::write(&rig.path, SESSION.replace("12", "13")).unwrap());
    changed(|rig| fs::write(&rig.path, "").unwrap());
    changed(|rig| {
        let other = rig.root.join("other");
        fs::write(&other, SESSION.replace("cold", "warm")).unwrap();
        fs::rename(other, &rig.path).unwrap();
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
    // One more or one less camera is no reason to end the program.
    let four = SESSION.to_owned() + "\n[camera3]\nhardware_id = \"cam-top\"\n";
    let other = Rig::new(&four);
    for (file, session) in [(rig.file(), other.file()), (other.file(), rig.file())] {
        let applied = support::applied(session.session(), |values| gain(values, Camera2, 4.5));
        let problem = file.save(&applied, at()).unwrap_err().problem;
        assert!(matches!(problem, SaveProblem::Differs), "{problem:?}");
    }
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
fn a_reload_does_not_follow_the_link_to_the_recording_directory_again() {
    let rig = Rig::new(SESSION);
    let link = rig.root.join("recordings");
    symlink("first", &link).unwrap();
    let file = rig.file();
    fs::remove_file(&link).unwrap();
    symlink("recordings", &link).unwrap();
    assert!(SessionFile::read(&rig.path).is_err());

    fs::write(&rig.path, SESSION.replace("6 dB", "3 dB")).unwrap();
    let reloaded = file.reload().unwrap();
    assert_eq!(reloaded.session().directory(), rig.root.join("first"));
    let gain_db = reloaded.session().tuned_values().cameras[&Camera1].gain_db;
    assert_eq!(gain_db, 3.0);
    // It also works again and after a save.
    let applied = applied(reloaded.session(), |values| gain(values, Camera2, 4.5));
    let saved = save(&reloaded.reload().unwrap(), &applied).file;
    let reloaded = saved.reload().unwrap();
    assert_eq!(reloaded.session().directory(), rig.root.join("first"));

    // Another name for the directory is followed, and here it leads nowhere.
    let other = SESSION.replace("\"recordings\"", "\"recordings/new\"");
    fs::write(&rig.path, other).unwrap();
    let error = file.reload().unwrap_err();
    assert!(matches!(error, ReloadError::Load(_)), "{error:?}");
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
        Err(ReloadError::FixedSettings { keys, .. }) => keys,
        other => panic!("{to}: {other:?}"),
    };
    assert_eq!(
        fixed("\"recordings\"", "\"elsewhere\""),
        ["recording.directory"]
    );
    assert_eq!(fixed("cam-back", "cam-front"), ["camera4.hardware_id"]);
    assert_eq!(fixed("us = 12", "us = 13"), ["hardware.pulse_width_us"]);
    match reload(SESSION.replace("[camera4]", "[camera3]")) {
        Err(ReloadError::FixedSettings {
            keys,
            added,
            removed,
            ..
        }) => assert_eq!(
            (keys.len(), added, removed),
            (0, vec![Camera3], vec![Camera4])
        ),
        other => panic!("{other:?}"),
    }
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
    assert_eq!(session.tuned_values().pre_trigger_frames, 32.0);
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

/// Changes the link `current.toml`, which leads to the session file.
type Relink = fn(&Path);

#[test]
fn nothing_is_saved_or_reloaded_if_the_path_leads_elsewhere() {
    let relinks: [(Relink, Option<&str>); 7] = [
        (
            |root| symlink("b/other.toml", root.join("current.toml")).unwrap(),
            Some("b/other.toml"),
        ),
        (
            |root| symlink("missing.toml", root.join("current.toml")).unwrap(),
            None,
        ),
        (|_| (), None),
        // A link that leads to itself, and one through a file.
        (
            |root| symlink("current.toml", root.join("current.toml")).unwrap(),
            None,
        ),
        (
            |root| symlink("b/other.toml/session.toml", root.join("current.toml")).unwrap(),
            None,
        ),
        // An editor that replaces the link by a file.
        (
            |root| fs::write(root.join("current.toml"), SESSION).unwrap(),
            Some("current.toml"),
        ),
        (
            |root| {
                fs::rename(root.join("a"), root.join("c")).unwrap();
                symlink("b", root.join("a")).unwrap();
                symlink("a/session.toml", root.join("current.toml")).unwrap();
            },
            Some("b/session.toml"),
        ),
    ];
    for (relink, now) in relinks {
        for late in [false, true] {
            let rig = Rig::new("");
            let root = &rig.root;
            for directory in ["a", "b"] {
                fs::create_dir(root.join(directory)).unwrap();
            }
            for path in ["a/session.toml", "b/session.toml", "b/other.toml"] {
                fs::write(root.join(path), SESSION).unwrap();
            }
            let link = root.join("current.toml");
            symlink("a/session.toml", &link).unwrap();
            let file = SessionFile::read(&link).unwrap();
            let applied = applied(file.session(), |values| gain(values, Camera2, 4.5));
            let change = || {
                fs::remove_file(&link).unwrap();
                relink(root);
            };
            if !late {
                change();
            }
            let result = file.save_then(&applied, at(), || {
                if late {
                    change()
                }
            });
            let error = result.unwrap_err();
            // The directory of the file is gone in the last case.
            let expected = now.map(|now| root.join(now));
            let reload = file.reload().unwrap_err();
            let prefix = format!("{}: ", link.display());
            assert!(error.to_string().starts_with(&prefix), "{error}");
            assert!(reload.to_string().starts_with(&prefix), "{reload}");
            match (&error.problem, reload) {
                (SaveProblem::OtherFile(saved), ReloadError::OtherFile { now, opened }) => {
                    assert_eq!((saved, &now), (&expected, &expected));
                    assert_eq!((&error.path, &opened), (&link, &link));
                }
                other => panic!("{other:?}"),
            }
            for path in [
                "a/session.toml",
                "b/session.toml",
                "b/other.toml",
                "c/session.toml",
            ] {
                let content = fs::read_to_string(root.join(path));
                assert!(content.is_err() || content.unwrap() == SESSION);
            }
            if root.join("c").exists() {
                fs::remove_file(root.join("a")).unwrap();
                fs::rename(root.join("c"), root.join("a")).unwrap();
            }
            let _ = fs::remove_file(&link);
            symlink("a/session.toml", &link).unwrap();
            file.reload().unwrap();
            save(&file, &applied);
            assert!(fs::read_to_string(&link).unwrap().contains("4.5"));
        }
    }

    // Without a link, the file itself can become one.
    let problem = refused(|rig| {
        fs::rename(&rig.path, rig.root.join("moved")).unwrap();
        symlink("moved", &rig.path).unwrap();
    });
    assert!(
        matches!(problem, SaveProblem::OtherFile(Some(_))),
        "{problem:?}"
    );
    for target in ["session.toml", "missing"] {
        let problem = refused(|rig| {
            fs::remove_file(&rig.path).unwrap();
            symlink(target, &rig.path).unwrap();
        });
        assert!(
            matches!(problem, SaveProblem::OtherFile(None)),
            "{problem:?}"
        );
    }
}

#[test]
fn a_directory_that_must_not_be_entered_is_a_problem_of_the_path() {
    let rig = Rig::new("");
    let private = rig.root.join("private");
    fs::create_dir(&private).unwrap();
    let path = private.join("session.toml");
    fs::write(&path, SESSION).unwrap();
    let link = rig.root.join("current.toml");
    symlink("private/session.toml", &link).unwrap();
    let file = SessionFile::read(&link).unwrap();
    let applied = applied(file.session(), |values| gain(values, Camera2, 4.5));
    fs::set_permissions(&private, Permissions::from_mode(0o000)).unwrap();
    // A privileged process can still traverse this directory.
    let accessible = fs::canonicalize(&link).is_ok();
    let result = file.save(&applied, at());
    let reload = file.reload();
    fs::set_permissions(&private, Permissions::from_mode(0o755)).unwrap();
    if accessible {
        return;
    }
    let error = result.unwrap_err();
    assert!(matches!(error.problem, SaveProblem::Path(_)), "{error:?}");
    let reload = reload.unwrap_err();
    let prefix = format!("{}: ", link.display());
    assert!(error.to_string().starts_with(&prefix), "{error}");
    assert!(reload.to_string().starts_with(&prefix), "{reload}");
    assert_eq!(fs::read_to_string(&path).unwrap(), SESSION);
}

/// Saves while `rename` takes the place of the last step.
fn save_with_rename(
    rename: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> (Rig, Result<Saved, SaveProblem>) {
    let rig = Rig::new(SESSION);
    let file = rig.file();
    let applied = applied(file.session(), |values| gain(values, Camera2, 4.5));
    let result = file.save_with(&applied, at(), fs::File::sync_all, || (), rename);
    assert_eq!(
        names(&rig.root)
            .iter()
            .filter(|name| name.ends_with(".tmp"))
            .count(),
        0
    );
    (rig, result.map_err(|error| error.problem))
}

#[test]
fn a_failed_rename_removes_the_temporary_file_before_reading_the_session_file() {
    use rustix::fs::inotify::{self, CreateFlags, ReadFlags, Reader, WatchFlags};

    let events = inotify::init(CreateFlags::NONBLOCK).unwrap();
    let (_rig, result) = save_with_rename(|new, path| {
        inotify::add_watch(&events, new.parent().unwrap(), WatchFlags::DELETE)?;
        inotify::add_watch(&events, path, WatchFlags::OPEN)?;
        Err(std::io::ErrorKind::TimedOut.into())
    });
    assert!(matches!(result, Err(SaveProblem::Write(_))));
    let mut buffer = [std::mem::MaybeUninit::uninit(); 512];
    let mut reader = Reader::new(events, &mut buffer);
    assert_eq!(reader.next().unwrap().events(), ReadFlags::DELETE);
    assert_eq!(reader.next().unwrap().events(), ReadFlags::OPEN);
}

/// The server of a network file system can rename the file and lose the answer.
#[test]
fn a_file_that_is_replaced_despite_an_error_is_saved() {
    let lost = || Err(std::io::ErrorKind::TimedOut.into());
    let (rig, result) = save_with_rename(|new, path| {
        fs::rename(new, path)?;
        lost()
    });
    let saved = result.unwrap();
    assert!(saved.not_synced.is_none());
    assert!(rig.content().contains("gain_db = 4.5"));
    assert_eq!(saved.file, rig.file());

    let (rig, result) = save_with_rename(|_, _| lost());
    let problem = result.unwrap_err();
    assert!(matches!(problem, SaveProblem::Write(_)), "{problem:?}");
    assert!(problem.is_file_as_known());
    assert_eq!(rig.content(), SESSION);

    // Neither the old nor the new content is there, or nothing can be read.
    let changes: [fn(&Path); 3] = [
        |path| fs::write(path, "other").unwrap(),
        |path| fs::remove_file(path).unwrap(),
        |path| {
            fs::remove_file(path).unwrap();
            fs::create_dir(path).unwrap();
        },
    ];
    for change in changes {
        let (_rig, result) = save_with_rename(|_, path| {
            change(path);
            lost()
        });
        let problem = result.unwrap_err();
        assert!(matches!(problem, SaveProblem::Uncertain(_)), "{problem:?}");
        assert!(!problem.is_file_as_known());
    }
}

#[test]
fn retrying_after_a_lost_reply_does_not_blame_another_program() {
    let rig = Rig::new(SESSION);
    let file = rig.file();
    let applied = applied(file.session(), |values| gain(values, Camera2, 4.5));
    let _ = save(&file, &applied);
    let written = rig.content();
    let error = file.save(&applied, at()).unwrap_err();
    assert!(matches!(error.problem, SaveProblem::Changed));
    assert!(!error.to_string().contains("another program"), "{error}");
    assert_eq!(rig.content(), written);
}

#[test]
fn every_message_says_what_happened_and_what_to_do() {
    let denied = || std::io::Error::from(std::io::ErrorKind::PermissionDenied);
    let wrong = || {
        let text = SESSION.replace("us = 12", "us = 0");
        cam_recorder_config::DeclaredSession::parse(text.as_bytes()).unwrap_err()
    };
    let other = || Some(PathBuf::from("/b/other.toml"));
    for (problem, expected) in [
        (
            SaveProblem::Gone,
            "the file is gone. The recorder did not change the file. Put it back and save again, \
             or use Export",
        ),
        (
            SaveProblem::OtherFile(other()),
            "this path does not lead to the file from the start of the session any more, but to \
             /b/other.toml. The recorder did not change the file. Put the file or the link back \
             and save again, or use Export",
        ),
        (
            SaveProblem::OtherFile(None),
            "this path does not lead to the file from the start of the session any more, but \
             nowhere. The recorder did not change the file. Put the file or the link back and \
             save again, or use Export",
        ),
        (
            SaveProblem::Path(denied()),
            "the path to the file cannot be followed: permission denied. The recorder did not \
             change the file. Correct that and save again, or use Export",
        ),
        (
            SaveProblem::Uncertain(denied()),
            "the file could not be replaced: permission denied. It is not known whether the file \
             changed. Look at the file and reload it, or use Export",
        ),
        (
            SaveProblem::Changed,
            "the file or its rights changed. This save did not change the \
             file. Reload it, or undo that change and save again, or use Export",
        ),
        (
            SaveProblem::ReadOnly,
            "the recorder must not write the file. The recorder did not change the file. Allow \
             it and save again, or use Export",
        ),
        (
            SaveProblem::Rights(denied()),
            "a new version could not keep the owner, rights and attributes: permission denied. \
             The recorder did not change the file. Use Export",
        ),
        (
            SaveProblem::Read(denied()),
            "the file cannot be read: permission denied. The recorder did not change the file. \
             Correct that and save again, or use Export",
        ),
        (
            SaveProblem::Write(denied()),
            "a new version cannot be written next to the file: permission denied. The recorder \
             did not change the file. Correct that and save again, or use Export",
        ),
        (
            SaveProblem::TooLong,
            "the file would have more than 4 MiB. The recorder did not change the file. Shorten \
             its comments and reload it, or use Export",
        ),
        (
            SaveProblem::ReadAgain(denied()),
            "the new version cannot be read again: permission denied. The recorder did not \
             change the file. Save again, or use Export",
        ),
        (
            SaveProblem::Unreadable(wrong()),
            "the new version would have a mistake: hardware.pulse_width_us must be a finite \
             positive number (got 0 us). The recorder did not change the file. This is a fault of the \
             recorder. Use Export",
        ),
        (
            SaveProblem::Differs,
            "the new version would not give the applied settings. The recorder did not change \
             the file. This is a fault of the recorder. Use Export",
        ),
    ] {
        let path = PathBuf::from("/a/session.toml");
        let error = crate::SaveError { path, problem };
        assert_eq!(error.to_string(), format!("/a/session.toml: {expected}"));
    }
    let path = || PathBuf::from("/a/session.toml");
    for (error, expected) in [
        (
            ReloadError::Load(cam_recorder_config::LoadError {
                path: path(),
                problem: cam_recorder_config::LoadProblem::Read(denied()),
            }),
            "permission denied. No setting was changed. Correct that and reload again, or use \
             Export to keep the settings",
        ),
        (
            ReloadError::Load(cam_recorder_config::LoadError {
                path: path(),
                problem: cam_recorder_config::LoadProblem::Config(wrong()),
            }),
            "hardware.pulse_width_us must be a finite positive number (got 0 us). No setting was \
             changed. Correct that and reload again, or use Export to keep the settings",
        ),
        (
            ReloadError::OtherFile {
                opened: path(),
                now: other(),
            },
            "this path does not lead to the file from the start of the session any more, but to \
             /b/other.toml. No setting was changed. Put the file or the link back and reload \
             again, or start a new session",
        ),
        (
            ReloadError::FixedSettings {
                path: path(),
                keys: vec!["hardware.pulse_width_us".into(), "preview.port".into()],
                added: vec![Camera3],
                removed: vec![Camera4],
            },
            "the file changes what stays fixed while a session runs: camera3 was added, camera4 \
             was removed, hardware.pulse_width_us, preview.port. No setting was changed. Undo \
             that in the file and reload again, or start a new session with it",
        ),
    ] {
        assert_eq!(error.to_string(), format!("/a/session.toml: {expected}"));
    }
    let not_synced = crate::NotSynced {
        path: path(),
        error: denied(),
    };
    assert_eq!(
        not_synced.to_string(),
        "/a/session.toml: the settings are saved, but the disk did not confirm it: permission \
         denied. After a power failure the file could be the old one again. Save again, or use \
         Export for a second copy"
    );
}

#[test]
fn a_full_disk_names_the_session_path_and_leaves_the_original_intact() {
    let rig = Rig::new(SESSION);
    let link = rig.root.join("current.toml");
    symlink("session.toml", &link).unwrap();
    let file = SessionFile::read(&link).unwrap();
    let applied = applied(file.session(), |values| gain(values, Camera2, 4.5));
    let full = || std::io::Error::from_raw_os_error(libc::ENOSPC);

    // A filesystem can run out of space flushing data or replacing the name.
    for on_rename in [false, true] {
        let error = file
            .save_with(
                &applied,
                at(),
                |new| {
                    if on_rename {
                        new.sync_all()
                    } else {
                        Err(full())
                    }
                },
                || assert!(on_rename),
                |_, _| Err(full()),
            )
            .unwrap_err();
        assert!(matches!(error.problem, SaveProblem::Write(_)), "{error:?}");
        assert!(error.problem.is_file_as_known());
        let message = error.to_string();
        assert!(
            message.starts_with(&format!("{}: ", link.display())),
            "{message}"
        );
        assert!(message.contains(&full().to_string()), "{message}");
        assert!(!message.contains(".session.toml."), "{message}");
        assert_eq!(rig.content(), SESSION);
        assert_eq!(fs::read_link(&link).unwrap(), Path::new("session.toml"));
        assert_eq!(names(&rig.root), ["current.toml", "session.toml"]);
    }
}

#[test]
fn a_directory_without_the_right_to_write_is_named_without_a_temporary_file() {
    let rig = Rig::new(SESSION);
    let file = rig.file();
    let applied = applied(file.session(), |values| gain(values, Camera2, 4.5));
    fs::set_permissions(&rig.root, Permissions::from_mode(0o555)).unwrap();
    let result = file.save(&applied, at());
    fs::set_permissions(&rig.root, Permissions::from_mode(0o755)).unwrap();
    // Root can write everywhere.
    let Err(error) = result else { return };
    assert!(matches!(error.problem, SaveProblem::Write(_)), "{error:?}");
    assert!(!error.to_string().contains(".session.toml."), "{error}");
}

#[test]
fn a_save_without_a_change_still_needs_confirmation_of_the_file_itself() {
    let rig = Rig::new(SESSION);
    let file = rig.file();
    let applied = applied(file.session(), |_| ());
    let fail = |old: &fs::File| {
        assert_eq!(old.metadata()?.ino(), fs::metadata(&rig.path)?.ino());
        Err(std::io::Error::other("file sync failed"))
    };
    let saved = file
        .save_with(&applied, at(), fail, || panic!(), |_, _| panic!())
        .unwrap();
    assert_eq!(
        saved.not_synced.unwrap().error.to_string(),
        "file sync failed"
    );
    assert_eq!(saved.file, file);
}

#[test]
fn a_save_without_a_change_asks_the_disk_again() {
    let rig = Rig::new(SESSION);
    let file = rig.file();
    let applied = applied(file.session(), |values| gain(values, Camera2, 4.5));
    // Without the right to read it, the directory can take a file but cannot be synced.
    fs::set_permissions(&rig.root, Permissions::from_mode(0o333)).unwrap();
    let results = file.save(&applied, at()).and_then(|first| {
        let again = first.file.save(&applied, at())?;
        Ok((first, again))
    });
    fs::set_permissions(&rig.root, Permissions::from_mode(0o755)).unwrap();
    let (first, again) = results.unwrap();
    // Root can read everywhere.
    if first.not_synced.is_none() {
        return;
    }
    assert_eq!(again.file, first.file);
    assert_eq!(again.not_synced.unwrap().path, rig.path);
    assert!(save(&again.file, &applied).not_synced.is_none());
    assert!(rig.content().contains("gain_db = 4.5"));
}

#[test]
fn a_file_that_would_become_too_long_is_not_written() {
    let limit = cam_recorder_config::MAX_DOCUMENT_BYTES;
    let long = format!("{SESSION}#{}", "x".repeat(limit - SESSION.len() - 1));
    let rig = Rig::new(&long);
    let file = rig.file();
    let applied = applied(file.session(), |values| gain(values, Camera2, 4.5));
    let problem = file.save(&applied, at()).unwrap_err().problem;
    assert!(matches!(problem, SaveProblem::TooLong), "{problem:?}");
    assert!(rig.content() == long);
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
    // A user namespace can report a group with no usable mapping.
    if let Err(error) = std::os::unix::fs::chown(&rig.path, None, Some(other)) {
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        return;
    }
    let file = rig.file();
    save(
        &file,
        &applied(file.session(), |values| gain(values, Camera2, 4.5)),
    );
    assert_eq!(fs::metadata(&rig.path).unwrap().gid(), other);
}

#[test]
fn rights_are_kept_and_respected() {
    // Writing takes the last three away from everybody but root.
    for mode in [0o640, 0o664, 0o600, 0o4750, 0o2750, 0o6755] {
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

/// An access list that gives a named user these rights, as Linux stores it.
fn access_list(user: u32, rights: u16) -> Vec<u8> {
    let entries: [(u16, u16, u32); 5] = [
        (0x01, 6, u32::MAX),
        (0x02, rights, user),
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
    let shared = Rig::new(SESSION);
    let set =
        |path: &Path, name, user| setxattr(path, name, &access_list(user, 4), XattrFlags::empty());
    let user = match set(&shared.path, access, 4321) {
        Ok(()) => 4321,
        Err(rustix::io::Errno::NOTSUP) => return,
        // The current user can be the only mapped user in a namespace.
        Err(rustix::io::Errno::INVAL) => {
            let user = rustix::process::getuid().as_raw();
            set(&shared.path, access, user).unwrap();
            user
        }
        Err(error) => panic!("{error}"),
    };
    let listed = |path: &Path| {
        let mut list = [0; 256];
        getxattr(path, access, &mut list).is_ok_and(|length| list[..length] == access_list(user, 4))
    };
    let save_one = |rig: &Rig| {
        let file = rig.file();
        save(
            &file,
            &applied(file.session(), |values| gain(values, Camera2, 4.5)),
        );
    };

    save_one(&shared);
    assert!(listed(&shared.path));

    // The directory gives such a list to every new file, but this one had none.
    let private = Rig::new(SESSION);
    fs::set_permissions(&private.path, Permissions::from_mode(0o640)).unwrap();
    set(&private.root, "system.posix_acl_default", user).unwrap();
    save_one(&private);
    assert!(!listed(&private.path));
    assert_eq!(fs::metadata(&private.path).unwrap().mode() & 0o7777, 0o640);

    // Another program takes the right away again. The mode stays the same.
    changed_late(
        |rig| set(&rig.path, access, user).unwrap(),
        |rig| {
            setxattr(
                &rig.path,
                access,
                &access_list(user, 0),
                XattrFlags::empty(),
            )
            .unwrap()
        },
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
