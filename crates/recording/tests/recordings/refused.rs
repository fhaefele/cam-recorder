use crate::edit::{CONFIGURATION, Copy, Edit, fixture};
use cam_recorder_recording::{
    FoundLayout, OpenError, OpenProblem, Playback, Recording, StoredJson, report::Report,
};
use rust_hdf5::{H5File, H5Group, H5Type};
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

/// Not even the attributes of the other file are looked at.
#[test]
fn a_link_named_like_a_recording_is_not_followed() {
    let other = Copy::named("valid.h5", "other.h5").edit(|root| {
        root.at("Video").number("cam_recorder_schema_version", 3);
    });
    let path = other.path.with_file_name("link.h5");
    let file = H5File::create(&path).unwrap();
    let root = file.root_group();
    root.create_external_link("Video", "other.h5", "/Video")
        .unwrap();
    file.close().unwrap();
    assert_eq!(
        error(&path).to_string(),
        "soft and external HDF5 links are not supported"
    );
}

#[test]
fn values_in_other_files_are_refused() {
    let copy = Copy::of("valid.h5").edit(|root| {
        let external = root.new_dataset::<u8>().shape([5]);
        let external = external.external(&[("other.raw", 0, 5)]);
        external.create("outside").unwrap();
    });
    assert_eq!(
        error(&copy.path).to_string(),
        "/outside: external and virtual HDF5 datasets are not supported"
    );
}

#[test]
fn structures_that_no_recorder_writes_are_refused() {
    let large_chunk = Copy::of("valid.h5").edit(|root| {
        let large = root.new_dataset::<u8>().shape([(64 << 20) + 1]);
        large.chunk(&[(64 << 20) + 1]).create("large").unwrap();
    });
    assert_eq!(
        error(&large_chunk.path).to_string(),
        "/large: an HDF5 chunk is larger than 64 MiB"
    );

    let too_large = "the HDF5 structure is too large for a recording";
    let nested = |depth: usize| {
        Copy::of("valid.h5").edit(|root| {
            let mut group = root.create_group("d").unwrap();
            for _ in 1..depth {
                group = group.create_group("d").unwrap();
            }
        })
    };
    assert!(Recording::open(&nested(16).path).is_ok());
    let problem = error(&nested(17).path).to_string();
    assert!(problem.ends_with(too_large), "{problem}");

    let contains_itself = Copy::of("valid.h5").edit(|root| {
        root.at("Video").link("loop", "/Video").unwrap();
    });
    let problem = error(&contains_itself.path).to_string();
    assert!(problem.ends_with(too_large), "{problem}");

    let many = Copy::of("valid.h5").edit(|root| {
        let first = root.create_group("many").unwrap();
        for number in 0..4100 {
            first
                .link(&number.to_string(), "/Video/recording/losses")
                .unwrap();
        }
    });
    let problem = error(&many.path).to_string();
    assert!(problem.ends_with(too_large), "{problem}");
}

#[test]
fn other_forms_of_hdf5_are_refused() {
    let cases: [(&str, &[u8]); 3] = [
        ("addresses of four bytes", &[4, 8]),
        ("lengths of four bytes", &[8, 4]),
        (
            "a start behind other data",
            &[8, 8, 0, 4, 0, 16, 0, 0, 0, 0, 0, 0, 2],
        ),
    ];
    for (case, start) in cases {
        let copy = Copy::of("valid.h5").patch(|bytes| {
            // The sizes, how many entries nodes have, and where the file starts.
            assert_eq!(bytes[13..][..12], [8, 8, 0, 4, 0, 16, 0, 0, 0, 0, 0, 0]);
            bytes[13..][..start.len()].copy_from_slice(start);
        });
        let expected = "cannot read this as an HDF5 file: an unusual form of HDF5";
        assert_eq!(error(&copy.path).to_string(), expected, "{case}");
    }
}

#[test]
fn types_in_objects_of_their_own_are_refused() {
    let commit = |root: &H5Group| {
        root.commit_datatype("type", u32::hdf5_type()).unwrap();
    };
    let unused = Copy::of("valid.h5").edit(commit);
    assert_eq!(
        error(&unused.path).to_string(),
        "/type: neither an HDF5 group nor a dataset"
    );

    let used = Copy::of("valid.h5").edit(|root| {
        commit(root);
        let values = root.new_dataset::<u32>().shape([2]);
        values.committed_type("/type").create("values").unwrap();
    });
    assert_eq!(
        error(&used.path).to_string(),
        "/values: shared HDF5 types and messages are not supported"
    );
}

/// Nothing else shows damage to a name in the files of the Python recorder.
#[test]
fn members_that_are_not_in_order_are_refused() {
    let copy = Copy::of("dropped-frame.h5").patch(|bytes| {
        let name = bytes.windows(10).position(|part| part == b"accounting");
        bytes[name.unwrap()] ^= b'a' ^ b'i';
    });
    let problem = error(&copy.path).to_string();
    let expected = "the members of an HDF5 group are not in order";
    assert!(problem.ends_with(expected), "{problem}");

    let twice = Copy::of("valid.h5")
        .edit(|root| {
            root.create_group("Same").unwrap();
            root.create_group("Some").unwrap();
        })
        .patch(|bytes| {
            let name = bytes.windows(5).rposition(|part| part == b"Some\0");
            bytes[name.unwrap() + 1] = b'a';
        });
    let problem = error(&twice.path).to_string();
    assert!(problem.ends_with(expected), "{problem}");
}

#[test]
fn a_header_that_contains_itself_is_refused() {
    let copy = Copy::of("valid.h5").patch(|bytes| {
        // A message that names another block with more messages.
        const NEXT: [u8; 8] = [0x10, 0, 0x10, 0, 0, 0, 0, 0];
        const BYTES: [u8; 8] = 24_u64.to_le_bytes();
        let next = bytes.windows(8).position(|part| part == NEXT).unwrap();
        bytes[next + 16..][..8].copy_from_slice(&BYTES);
        let address: [u8; 8] = bytes[next + 8..][..8].try_into().unwrap();
        let block = u64::from_le_bytes(address) as usize;
        bytes[block..][..24].copy_from_slice(&[NEXT, address, BYTES].concat());
    });
    let problem = error(&copy.path).to_string();
    let expected = "the header of an object contains itself";
    assert!(problem.ends_with(expected), "{problem}");
}

#[test]
fn a_damaged_session_file_is_not_returned() {
    let with = |text: &str| {
        let copy = Copy::of("valid.h5").edit(|root| root.at(CONFIGURATION).session_file(text));
        let result = copy.open().effective_toml();
        // An inspection must say what an export refuses.
        assert_eq!(Report::new(&copy.path).has_errors(), result.is_err());
        result
    };
    assert!(with("schema_version = 0x2\n").is_ok());
    for text in ["schema_version = 3", "schema_version = \"2\"", "x = 2"] {
        let problem = "unsupported effective-session.toml schema";
        assert_eq!(with(text).unwrap_err(), problem);
    }
    // The line itself is not repeated, it can contain anything.
    let problem = with("schema_version = 2\nsecret = = 1").unwrap_err();
    let start = "invalid embedded effective-session.toml: line 2: ";
    assert!(problem.starts_with(start), "{problem}");
    assert!(!problem.contains("secret"), "{problem}");
    let problem = with("schema_version = 2\n\u{1}x = 1").unwrap_err();
    assert!(problem.starts_with(start), "{problem}");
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

/// A dataset has its size twice, as its shape and type and as stored bytes.
#[test]
fn settings_are_never_cut_short() {
    let copy = Copy::of("valid.h5").patch(|bytes| {
        // The width of the text.
        assert_eq!(bytes[6372], 61);
        bytes[6372] ^= 32;
    });
    let problem = "the stored value does not have its declared size";
    let error = copy.open().effective_toml().unwrap_err();
    assert!(error.ends_with(problem), "{error}");
    let place = "/Video/recording/configuration/effective-session.toml";
    assert_eq!(copy.problems(), [format!("{place}: {problem}")]);
}

/// The new name keeps the order of the members.
#[test]
fn a_part_with_a_damaged_name_is_not_taken_for_a_missing_one() {
    let copy = Copy::of("valid.h5").patch(|bytes| {
        assert_eq!(&bytes[27288..27298], b"accounting");
        bytes[27297] ^= 1;
    });
    let problem = "/Video/Camera_1: unexpected member accountinf";
    assert_eq!(copy.problems(), [problem]);
    assert!(Report::new(&copy.path).has_errors());
}

#[test]
fn a_later_validation_and_data_beside_the_recording_are_allowed() {
    let copy = Copy::of("valid.h5").edit(|root| {
        let validation = root.group("Video/recording").unwrap();
        let validation = validation.create_group("validation").unwrap();
        validation.create_group("led_alignment").unwrap();
        root.create_group("Audio").unwrap();
    });
    assert_eq!(copy.problems(), [""; 0]);
}

/// Another kind of header entry would hide the settings that the cameras
/// confirmed, and with them how the images are turned.
#[test]
fn no_flipped_bit_makes_the_settings_disappear() {
    let copy = Copy::of("valid.h5");
    let valid = std::fs::read(&copy.path).unwrap();
    let name = b"resolved_configuration_json\0";
    let name = valid.windows(name.len()).position(|part| part == name);
    // Before the name are the kind and the size of the entry, its flags and the
    // sizes of the parts of the attribute.
    let start = name.unwrap() - 16;
    assert_eq!(valid[start], 0x0c);
    let mut opened = 0;
    for bit in start * 8..(start + 16) * 8 {
        let mut bytes = valid.clone();
        bytes[bit / 8] ^= 1 << (bit % 8);
        std::fs::write(&copy.path, bytes).unwrap();
        if let Ok(recording) = Recording::open(&copy.path) {
            opened += 1;
            let is_known = matches!(
                recording.contents().configuration.applied,
                StoredJson::Object(_)
            );
            let has_errors = recording.findings().errors().next().is_some();
            assert!(is_known || has_errors, "bit {bit}");
        }
    }
    assert!(opened > 0);
}

fn problem_when_opened(path: &Path, bytes: &[u8]) -> Option<String> {
    std::fs::write(path, bytes).unwrap();
    Recording::open(path).err().map(|error| error.to_string())
}

/// The recorder's counters are optional, so nothing else would miss them.
#[test]
fn no_entry_can_disappear_from_the_header_of_an_object() {
    let copy = Copy::of("valid.h5");
    let valid = std::fs::read(&copy.path).unwrap();
    let u16_at = |at: usize| u16::from_le_bytes([valid[at], valid[at + 1]]);

    let name = b"accepted_frames\0";
    let name = valid.windows(name.len()).position(|part| part == name);
    let entry = name.unwrap() - 16;
    assert_eq!(u16_at(entry), 0x0c);
    let mut of_another_kind = valid.clone();
    of_another_kind[entry] = 0x0d;
    let problem = problem_when_opened(&copy.path, &of_another_kind).unwrap();
    let unusual = "an unusual entry in the header of an object";
    assert!(problem.ends_with(unusual), "{problem}");

    // Version 1, one entry or more, one link to the object, and a gap.
    let is_header = |at: &usize| {
        let bytes = &valid[*at..at + 16];
        bytes[..2] == [1, 0]
            && u16_at(at + 2) > 0
            && bytes[4..8] == [1, 0, 0, 0]
            && bytes[8..12] != [0; 4]
            && bytes[12..] == [0; 4]
    };
    let headers: Vec<_> = (0..valid.len() - 16).step_by(8).filter(is_header).collect();
    let mut found = 0;
    for header in headers {
        for count in [u16_at(header + 2) - 1, u16_at(header + 2) + 1] {
            let mut bytes = valid.clone();
            bytes[header + 2..header + 4].copy_from_slice(&count.to_le_bytes());
            let problem = problem_when_opened(&copy.path, &bytes);
            let expected = "the header of an object has another number of messages";
            let is_expected = |problem: &String| problem.ends_with(expected);
            assert!(
                problem.as_ref().is_some_and(is_expected),
                "{header} {problem:?}"
            );
            found += 1;
        }
    }
    assert!(found > 40, "{found}");
}

#[test]
fn an_entry_cannot_hide_the_next_one() {
    let copy = Copy::of("valid.h5").patch(|bytes| {
        let name = b"accepted_frames\0";
        let name = bytes.windows(name.len()).position(|part| part == name);
        let size = name.unwrap() - 14;
        assert_eq!(bytes[size], 56);
        bytes[size] = 120;
    });
    let problems = [
        "/Video/Camera_1/accounting/@accepted_frames: unexplained bytes after the value",
        "Camera_1: accounting/accepted_frames must be 5",
    ];
    assert_eq!(copy.problems(), problems);
}

#[test]
fn no_member_can_disappear_from_the_index_of_a_group() {
    let copy = Copy::of("valid.h5");
    let valid = std::fs::read(&copy.path).unwrap();
    let mut found = [0, 0];
    for at in (0..valid.len() - 8).step_by(8) {
        let kind = match &valid[at..at + 5] {
            b"SNOD\x01" => 0,
            b"TREE\0" => 1,
            _ => continue,
        };
        // A group without members has an empty tree.
        if valid[at + 6] == 0 {
            continue;
        }
        let mut bytes = valid.clone();
        bytes[at + 6] -= 1;
        std::fs::write(&copy.path, bytes).unwrap();
        // Without the group of the recording, it is not one.
        let Ok(recording) = Recording::open(&copy.path) else {
            continue;
        };
        found[kind] += 1;
        let expected = "the index of this group has more entries than it says";
        let mut errors = recording.findings().errors();
        assert!(errors.any(|error| error.problem == expected), "{at}");
    }
    assert!(found.into_iter().min() >= Some(9), "{found:?}");
}

/// One wrong bit in the unused space does not touch the recording. Old versions
/// of HDF5 leave remains there, so they mean nothing beside the recording.
#[test]
fn remains_after_the_last_member_leave_a_recording_playable() {
    for (group, is_reported) in [("Audio", false), ("Video/recording/validation", true)] {
        let copy = Copy::of("valid.h5")
            .edit(|root| {
                let group = root.create_group(group).unwrap();
                group.create_group("synthetic").unwrap();
            })
            .patch(|bytes| {
                // The new group is at the end of the file.
                let index = bytes
                    .windows(8)
                    .rposition(|part| part == b"SNOD\x01\0\x01\0");
                let after_first_entry = index.unwrap() + 8 + 40;
                bytes[after_first_entry + 50] = 4;
            });
        let problem = format!("/{group}: the index of this group has more entries than it says");
        let expected = if is_reported { vec![problem] } else { vec![] };
        assert_eq!(copy.problems(), expected);
        let recording = copy.open();
        assert!(matches!(recording.playback(), Playback::Ready(_)));
        assert!(recording.read_image(1, 4).is_ok());
    }
}

#[test]
fn a_comment_is_only_refused_inside_the_recording() {
    for (group, is_refused) in [("Audio", false), ("Video/recording/validation", true)] {
        let copy = Copy::of("valid.h5")
            .edit(|root| {
                let group = root.create_group(group).unwrap();
                group.number("synthetic comment", 1);
            })
            .patch(|bytes| {
                let name = b"synthetic comment\0";
                let name = bytes.windows(name.len()).position(|part| part == name);
                let kind = name.unwrap() - 16;
                assert_eq!(bytes[kind], 0x0c);
                bytes[kind] = 0x0d;
            });
        let problem = Recording::open(&copy.path).err().map(|e| e.to_string());
        let unusual = "an unusual entry in the header of an object";
        let expected = is_refused.then(|| format!("/{group}: {unusual}"));
        assert_eq!(problem, expected);
    }
}
