use crate::edit::{Copy, Edit, fixture};
use cam_recorder_recording::{FoundLayout, OpenError, OpenProblem, Recording, report::Report};
use rust_hdf5::H5File;
use std::path::Path;

fn error(path: &Path) -> OpenError {
    match Recording::open(path) {
        Ok(_) => panic!("{} was opened", path.display()),
        Err(error) => error,
    }
}

fn found_layout(path: &Path) -> FoundLayout {
    match error(path).problem {
        OpenProblem::UnsupportedLayout(found) => found,
        other => panic!("{other:?}"),
    }
}

#[test]
fn other_versions_are_refused_with_the_version_that_was_found() {
    for version in [1, 2, 3, 5] {
        let copy = Copy::of("valid.h5").edit(|root| {
            root.at("Video")
                .number("cam_recorder_schema_version", version);
        });
        assert_eq!(
            error(&copy.path).to_string(),
            format!(
                "unsupported recording layout: expected cam-recorder Video schema 4 \
                 (found source \"cam-recorder\", version {version})"
            )
        );
        assert!(Report::new(&copy.path).has_errors());
    }
}

#[test]
fn files_without_a_readable_marker_are_refused() {
    let copy = Copy::of("valid.h5").edit(|root| {
        root.at("Video")
            .boolean("cam_recorder_schema_version", true);
        root.at("Video").text("source", "another\u{1b}writer");
    });
    assert_eq!(
        found_layout(&copy.path),
        FoundLayout::Marked {
            source: "\"another\\u{1b}writer\"".into(),
            version: "of another type".into()
        }
    );

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("other.h5");
    let file = H5File::create(&path).unwrap();
    file.create_group("recording").unwrap();
    file.create_group("cameras").unwrap();
    file.close().unwrap();
    assert_eq!(found_layout(&path), FoundLayout::BeforeVersions);

    H5File::create(&path).unwrap().close().unwrap();
    assert_eq!(found_layout(&path), FoundLayout::Foreign);
}

#[test]
fn files_that_were_cut_off_are_refused() {
    let copy = Copy::of("valid.h5");
    let bytes = std::fs::read(&copy.path).unwrap();
    for length in [0, 1, 8, 95, 96, 2048, bytes.len() / 2, bytes.len() - 1] {
        std::fs::write(&copy.path, &bytes[..length]).unwrap();
        let error = error(&copy.path);
        assert_eq!(error.file_bytes, Some(length as u64));
        assert!(
            matches!(error.problem, OpenProblem::Unreadable(_)),
            "{length}"
        );
    }
}

#[test]
fn links_that_lead_elsewhere_are_refused() {
    let copy = Copy::of("valid.h5").edit(|root| {
        root.create_soft_link("shortcut", "/Video").unwrap();
    });
    assert!(
        error(&copy.path)
            .to_string()
            .contains("links are not supported")
    );

    let copy = Copy::of("valid.h5").edit(|root| {
        root.create_external_link("elsewhere", "other.h5", "/Video")
            .unwrap();
    });
    assert!(
        error(&copy.path)
            .to_string()
            .contains("links are not supported")
    );
}

#[test]
fn directories_and_missing_files_are_refused() {
    let directory = fixture("");
    let problem = error(&directory);
    assert_eq!(problem.file_bytes, None);
    assert!(problem.to_string().contains("this is a directory"));

    let missing = error(&fixture("missing.h5"));
    assert!(matches!(
        missing.problem,
        OpenProblem::File(error) if error.kind() == std::io::ErrorKind::NotFound
    ));
}

/// Opening a pipe that nobody writes to would wait forever.
#[cfg(unix)]
#[test]
fn pipes_and_devices_are_refused_without_waiting() {
    let directory = tempfile::tempdir().unwrap();
    let pipe = directory.path().join("pipe.h5");
    let made = std::process::Command::new("mkfifo").arg(&pipe).status();
    assert!(made.unwrap().success());

    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for path in [pipe.as_path(), Path::new("/dev/zero")] {
            send.send(error(path).to_string()).unwrap();
        }
    });
    for _ in 0..2 {
        let problem = receive.recv_timeout(std::time::Duration::from_secs(20));
        assert_eq!(problem.unwrap(), "a recording must be a regular file");
    }
}
