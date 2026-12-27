use crate::{
    browser::{Browser, Picture},
    synthetic::{Camera, Recording},
};
use cam_recorder_playback::{Collection, Sources};

fn browser(recording: &Recording) -> (tempfile::TempDir, Browser) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("clip.h5");
    recording.write_with_log(&path);
    let browser = Browser::of_files(&[&path]);
    (directory, browser)
}

fn turned_clockwise(picture: &Picture) -> Picture {
    let (width, height) = (picture.height, picture.width);
    let places = (0..height).flat_map(|row| (0..width).map(move |column| (row, column)));
    let samples = places
        .map(|(row, column)| picture.samples[(picture.height - 1 - column) * picture.width + row]);
    Picture {
        width,
        height,
        samples: samples.collect(),
    }
}

/// The camera turned the image counter-clockwise, so the browser has to turn it
/// clockwise.
#[test]
fn turning_an_image_as_described_shows_it_upright() {
    let upright = Picture {
        width: 3,
        height: 2,
        samples: vec![10, 11, 12, 20, 21, 22],
    };
    let turned_90 = Picture {
        width: 2,
        height: 3,
        samples: vec![12, 22, 11, 21, 10, 20],
    };
    for (orientation, stored) in [(90, turned_90), (270, turned_clockwise(&upright))] {
        let turn = orientation / 90;
        let restored = (0..turn).fold(stored, |picture, _| turned_clockwise(&picture));
        assert_eq!(restored, upright, "{orientation}");

        let mut camera = Camera::new(1, 0..4);
        camera.orientation = orientation;
        let (_directory, browser) = browser(&Recording::new(vec![camera.clone()]));
        let described = browser.recording();
        assert_eq!(described["cameras"][0]["turn_clockwise"], orientation);
        // The file itself is not turned, so it cannot happen twice.
        let id = described["recording_id"].as_str().unwrap();
        let picture = browser
            .frame(id, 1, "recorded")
            .unwrap()
            .picture(0)
            .unwrap();
        assert_eq!((picture.width, picture.height), (7, 5));
        assert_eq!(picture.samples, camera.samples(0, 1));
    }
}

#[test]
fn deep_samples_are_exact_and_settings_only_change_what_is_shown() {
    let mut camera = Camera::new(1, 0..4);
    camera.bits = 12;
    let mut recording = Recording::new(vec![camera.clone()]);
    recording.shade = 4000;
    let (_directory, browser) = browser(&recording);
    let id = browser.recording()["recording_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let picture = |others: &[(&str, &str)]| {
        let shown = browser.frame_with(&id, 2, "recorded", others);
        shown.map(|shown| shown.picture(0).unwrap())
    };

    let samples = camera.samples(4000, 2);
    let aligned: Vec<_> = samples.iter().map(|sample| sample << 4).collect();
    assert_eq!(picture(&[]).unwrap().samples, aligned);
    let brighter = picture(&[("settings", r#"{"hdrEnabled": true}"#)]).unwrap();
    let eight: Vec<_> = samples.iter().map(|sample| sample >> 4).collect();
    assert!(
        brighter
            .samples
            .iter()
            .zip(&eight)
            .all(|(shown, stored)| shown >= stored)
    );
    assert_ne!(brighter.samples, eight);
    let reduced = picture(&[("reduction", "4")]).unwrap();
    assert_eq!((reduced.width, reduced.height), (2, 2));
    assert_eq!(picture(&[]).unwrap().samples, aligned);

    assert!(
        picture(&[("settings", r#"{"x": 1}"#)])
            .unwrap_err()
            .contains("unknown field")
    );
    for unknown in ["3", "", "1,1"] {
        assert!(picture(&[("reduction", unknown)]).is_err(), "{unknown}");
    }
}

/// Coloured marks have three bytes per pixel, and noise cannot be compressed.
#[test]
fn four_full_images_of_pure_noise_are_shown_with_every_adjustment() {
    for bits in [8, 12] {
        let cameras = (1..5).map(|slot| {
            let mut camera = Camera::new(slot, 0..2);
            (camera.width, camera.height) = (2448, 2048);
            (camera.bits, camera.is_noise) = (bits, true);
            camera
        });
        let mut recording = Recording::new(cameras.collect());
        recording.pre = 1;
        let (_directory, browser) = browser(&recording);
        let id = browser.ids("clip.h5").remove(0);
        let all = r#"{"hdrEnabled": true, "claheEnabled": true, "clipping": true, "edges": true}"#;
        for settings in ["{}", all] {
            let shown = browser.frame_with(&id, 1, "recorded", &[("settings", settings)]);
            let shown = shown.unwrap_or_else(|error| panic!("{bits} bits, {settings}: {error}"));
            let cameras = shown.header["cameras"].as_array().unwrap();
            assert!(cameras.iter().all(|camera| camera["state"] == "image"));
        }
    }
}

#[test]
fn images_that_are_too_large_are_refused_with_their_size() {
    let cameras = [1, 2].map(|slot| {
        let mut camera = Camera::new(slot, 0..2);
        (camera.width, camera.height) = (6000, 4000);
        camera
    });
    let mut recording = Recording::new(cameras.into());
    recording.pre = 1;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("clip.h5");
    recording.write(&path);
    let problem = Collection::open(Sources {
        files: vec![path],
        ..Sources::default()
    });
    let problem = problem.err().unwrap();
    assert!(
        problem.contains("has 48.0 megapixels together, and no more than 44.7 can"),
        "{problem}"
    );
}

/// The images themselves are not too large.
#[test]
fn a_recording_whose_chunks_need_too_much_memory_is_refused() {
    let cameras = [1, 2].map(|slot| {
        let mut camera = Camera::new(slot, 0..2);
        (camera.width, camera.height) = (5500, 4000);
        camera.images_per_chunk = 2;
        camera
    });
    let mut recording = Recording::new(cameras.into());
    recording.pre = 1;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("clip.h5");
    recording.write(&path);
    let problem = Collection::open(Sources {
        files: vec![path],
        ..Sources::default()
    });
    let problem = problem.err().unwrap();
    assert!(
        problem.contains("so many images share a chunk"),
        "{problem}"
    );
}

#[test]
fn a_damaged_image_is_withheld_with_a_reason_and_no_other() {
    let recording = Recording::simple(5);
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("clip.h5");
    recording.write_with_log(&path);
    recording.damage(&path, 1, 4);

    let browser = Browser::of_files(&[&path]);
    let id = browser.recording()["recording_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let shown = browser.frame(&id, 4, "timestamps").unwrap();
    assert_eq!(
        shown.picture(0).unwrap().samples,
        recording.cameras[0].samples(5, 4)
    );
    assert_eq!(shown.picture(1).unwrap_err(), "unreadable");
    let error = shown.header["cameras"][1]["error"].as_str().unwrap();
    assert!(
        error.starts_with("stored image 4, counted from 0, "),
        "{error}"
    );
    for position in [3, 5] {
        let shown = browser.frame(&id, position, "timestamps").unwrap();
        assert!(shown.picture(1).is_ok(), "{position}");
    }
}

#[test]
fn a_camera_without_a_configuration_shows_its_hardware_id() {
    let mut recording = Recording::simple(0);
    let names = |recording: &Recording| {
        let (_directory, browser) = browser(recording);
        let described = browser.recording();
        [0, 1].map(|camera| {
            described["cameras"][camera]["name"]
                .as_str()
                .unwrap()
                .to_owned()
        })
    };
    assert_eq!(names(&recording), ["camera1", "camera2"]);
    recording.configured = false;
    assert_eq!(names(&recording), ["SYN-1", "SYN-2"]);
}

#[test]
fn numbers_of_any_size_are_described() {
    let mut recording = Recording::simple(0);
    recording.drift_ns = -i128::from(u64::MAX) * 1000;
    let (_directory, browser) = browser(&recording);
    let response = browser.send(cam_recorder_web::Method::Get, "/api/recording", &[]);
    let text = String::from_utf8(response.body()).unwrap();
    assert!(
        text.contains("\"drift_ns\":-18446744073709551615000"),
        "{text}"
    );
}

#[test]
fn positions_outside_of_the_recording_and_unknown_requests_are_refused() {
    let (_directory, browser) = browser(&Recording::simple(0));
    let id = browser.recording()["recording_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let error = |id: &str, position, order| browser.frame(id, position, order).err().unwrap();
    assert_eq!(
        error(&id, 10, "timestamps"),
        "frame position outside recording"
    );
    assert_eq!(
        error(&id, u64::MAX, "recorded"),
        "frame position outside recording"
    );
    assert_eq!(error(&id, 0, "other"), "unknown playback alignment");
    assert_eq!(error("99", 0, "recorded"), "unknown recording selection");
    assert_eq!(error("x", 0, "recorded"), "unknown recording selection");

    use cam_recorder_web::Method::{Get, Post};
    let other = [("collection_id", "other")];
    for (method, path) in [
        (Get, "/api/collection"),
        (Get, "/api/recording"),
        (Post, "/api/selection"),
    ] {
        let error = browser.json(method, path, &other).unwrap_err();
        assert!(error.contains("started again"), "{path}: {error}");
        let wrong = if method == Get { Post } else { Get };
        assert_eq!(browser.send(wrong, path, &[]).status(), 405);
    }
}

#[test]
fn opening_an_unfinished_file_shows_the_other_camera_and_names_the_missing_images() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("clip.incomplete.h5");
    let mut bytes = include_bytes!("../../../recording/tests/data/valid.h5").to_vec();
    let node = bytes.windows(5).rposition(|b| b == b"TREE\x01").unwrap();
    bytes[node] = 0;
    std::fs::write(&path, bytes).unwrap();
    let browser = Browser::of_files(&[&path]);
    let details = browser.recording();
    let problems = details["problems"].to_string();
    assert!(problems.contains("unfinished"), "{problems}");
    assert!(problems.contains("stored images 0-4"), "{problems}");
    let id = details["recording_id"].as_str().unwrap();
    let shown = browser.frame(id, 4, "recorded").unwrap();
    assert_eq!(shown.picture(0).unwrap().samples[0], (616 + 4 * 131) % 256);
    assert_eq!(shown.picture(1).unwrap_err(), "unreadable");
}
