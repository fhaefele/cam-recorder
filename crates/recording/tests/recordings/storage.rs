//! Where a file has its values.

use crate::{
    edit::{CAMERA_3, Copy, Edit, TRIGGER},
    images::{first_camera_entries, is_refused},
};
use cam_recorder_recording::{Playback, report::Report};

const CAMERA_2: &str = "Video/Camera_2";

fn position(bytes: &[u8], part: &[u8]) -> usize {
    let mut parts = bytes.windows(part.len());
    parts.position(|bytes| bytes == part).unwrap()
}

fn numbers<const N: usize>(values: [u64; N]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

/// Where the address of these stored values stands.
fn address_of(bytes: &[u8], values: &[u8]) -> usize {
    position(bytes, &(position(bytes, values) as u64).to_le_bytes())
}

/// Nothing else in this file says which numbers the images have.
#[test]
fn a_camera_does_not_get_the_frame_numbers_of_another_one() {
    let (left, right) = (numbers([41, 42, 43]), numbers([91, 92, 93]));
    let sound = Copy::of("bare.h5");
    assert!(matches!(sound.open().playback(), Playback::Ready(_)));
    let copy = sound.patch(|bytes| {
        let of_left = address_of(bytes, &left);
        let of_right = address_of(bytes, &right);
        bytes.copy_within(of_left..of_left + 8, of_right);
    });
    for (own, other) in [("Camera_1", "Camera_2"), ("Camera_2", "Camera_1")] {
        let problem = format!("shares a part of the file with /Video/{other}/frame_id");
        is_refused(&copy, &format!("/Video/{own}/frame_id: {problem}"));
    }
    assert_eq!(copy.open().contents().cameras[1].frame_ids, None);
}

/// Columns that are never read are read by other programs.
#[test]
fn a_column_that_is_not_read_must_be_in_the_file_as_well() {
    let ticks = numbers([1, 2, 3, 4, 5].map(|frame| 7_000_000_040 + (frame - 1) * 10_000_000));
    let place = "/Video/Camera_1/observations/device_timestamp_ns";
    for address in [1 << 16, u64::MAX - 8] {
        let copy = Copy::of("valid.h5").patch(|bytes| {
            let of_ticks = address_of(bytes, &ticks);
            bytes[of_ticks..][..8].copy_from_slice(&address.to_le_bytes());
        });
        is_refused(&copy, &format!("{place}: a part lies outside the file"));
    }
}

/// What is left after the declared end of an interrupted change is not part of
/// the file.
#[test]
fn nothing_after_the_declared_end_belongs_to_the_recording() {
    let copy = Copy::of("valid.h5").patch(|bytes| {
        let end = bytes.len() as u64;
        assert_eq!(bytes[40..48], end.to_le_bytes());
        bytes[41] ^= 0x80;
    });
    assert!(Report::new(&copy.path).has_errors());
    assert!(cam_recorder_recording::Recording::open(&copy.path).is_err());

    let longer = Copy::of("valid.h5").patch(|bytes| bytes.extend([7; 5000]));
    assert_eq!(longer.problems(), [""; 0]);

    // The last value of the file ends exactly there.
    let one_byte = Copy::of("valid.h5").patch(|bytes| bytes[40] -= 1);
    assert!(Report::new(&one_byte.path).has_errors());
}

#[test]
fn no_two_datasets_share_a_part_of_the_file() {
    let ticks = |camera: u64| {
        numbers([0, 1, 2, 3, 4].map(|frame| 7_000_000_040 + camera * 300 + frame * 10_000_000))
    };
    let received = numbers([0, 1, 2, 3, 4].map(|frame| 7_000_000_005 + frame * 10_000_000));
    // The end of one and the start of the other.
    let copy = Copy::of("valid.h5").patch(|bytes| {
        let start = position(bytes, &received) as u64;
        let of_ticks = address_of(bytes, &ticks(1));
        bytes[of_ticks..][..8].copy_from_slice(&(start + 32).to_le_bytes());
    });
    let problems = copy.problems();
    let ends = "/Video/Camera_1/observations/received_timestamp_ns: shares a part of the file with";
    assert!(
        problems.iter().any(|p| p.starts_with(ends)),
        "{problems:#?}"
    );

    // The header of the file.
    let copy = Copy::of("valid.h5").patch(|bytes| {
        let of_ticks = address_of(bytes, &ticks(0));
        bytes[of_ticks..][..8].copy_from_slice(&40_u64.to_le_bytes());
    });
    let place = "/Video/Camera_1/observations/device_timestamp_ns";
    is_refused(
        &copy,
        &format!("{place}: lies in the structure of the file"),
    );
}

/// One wrong address gives a group the members of another one.
#[test]
fn two_groups_do_not_have_the_same_members() {
    let copy = Copy::of("valid.h5").patch(|bytes| {
        let mut indexes = bytes.windows(5).enumerate().rev();
        let mut last_index = || indexes.find(|(_, part)| part == b"TREE\0").unwrap().0;
        let [one, other] = [last_index(), last_index()].map(|at| (at as u64).to_le_bytes());
        // The address of the names follows.
        let with_names = position(bytes, &other);
        let with_names = bytes[with_names..][..16].to_vec();
        while let Some(at) = bytes.windows(8).position(|part| part == one) {
            bytes[at..][..16].copy_from_slice(&with_names);
        }
    });
    let report = Report::new(&copy.path);
    assert!(report.has_errors());
    let error = cam_recorder_recording::Recording::open(&copy.path)
        .err()
        .unwrap();
    let problem = "two HDF5 objects share a part of the file";
    assert!(error.to_string().contains(problem), "{error}");
}

#[test]
fn a_column_does_not_lie_in_an_index_of_images() {
    let received = numbers([0, 1, 2, 3, 4].map(|frame| 7_000_000_005 + frame * 10_000_000));
    let copy = Copy::of("valid.h5").patch(|bytes| {
        let of_received = address_of(bytes, &received);
        let after_last_image = first_camera_entries(bytes)[4] + 48;
        let address = (after_last_image as u64 + 40).to_le_bytes();
        bytes[of_received..][..8].copy_from_slice(&address);
    });
    let problem = "/Video: an index of images shares a part of the file with something else";
    is_refused(&copy, problem);
}

#[test]
fn an_image_does_not_lie_in_the_values_of_a_column() {
    let received = numbers([0, 1, 2, 3, 4].map(|frame| 7_000_000_005 + frame * 10_000_000));
    let copy = Copy::of("valid.h5").patch(|bytes| {
        let start = position(bytes, &received) as u64;
        let entry = first_camera_entries(bytes)[0];
        bytes[entry + 40..][..8].copy_from_slice(&(start + 39).to_le_bytes());
    });
    let problem = "/Video: an image shares a part of the file with something else";
    is_refused(&copy, problem);
}

#[test]
fn a_disputed_frame_number_cannot_contradict_the_trigger_boundary() {
    let copy = Copy::of("valid.h5").edit(|root| {
        root.at(TRIGGER).column("boundary_frame_id", &[42_u64, 43]);
        let camera = root.at(CAMERA_3);
        camera.delete_link("frame_id").unwrap();
        camera.link("frame_id", "/Video/Camera_1/frame_id").unwrap();
    });
    let recording = copy.open();
    assert!(matches!(recording.playback(), Playback::Refused(_)));
    let problems = copy.problems();
    assert!(
        !problems
            .iter()
            .any(|p| p.contains("last pre-trigger boundary")),
        "{problems:?}"
    );
}

/// Images and observations can have the same columns, but nothing else has two
/// names.
#[test]
fn a_part_of_a_camera_does_not_belong_to_another_one() {
    let same = "is the same HDF5 object as";
    let copy = Copy::of("bare.h5").edit(|root| {
        let camera = root.at(CAMERA_2);
        camera.delete_link("settings").unwrap();
        camera.link("settings", "/Video/Camera_1/settings").unwrap();
    });
    is_refused(
        &copy,
        &format!("/Video/Camera_2/settings: {same} /Video/Camera_1/settings"),
    );
    // Both cameras of the first file have frame numbers of their own, and those of
    // the second one share them with their observations.
    for name in ["bare.h5", "valid.h5"] {
        let copy = Copy::of(name).edit(|root| {
            let other = root.at("Video").group_names().unwrap();
            let other = other.iter().rfind(|name| name.starts_with("Camera_"));
            let camera = root.at("Video").at(other.unwrap());
            camera.delete_link("frame_id").unwrap();
            camera.link("frame_id", "/Video/Camera_1/frame_id").unwrap();
        });
        let recording = copy.open();
        assert!(matches!(recording.playback(), Playback::Refused(_)));
        for camera in &recording.contents().cameras {
            assert_eq!(camera.frame_ids, None, "{name} {}", camera.group);
        }
    }
    let copy = Copy::of("valid.h5").edit(|root| {
        let camera = root.at(CAMERA_3).at("observations");
        camera.delete_link("received_timestamp_ns").unwrap();
        let other = "/Video/Camera_3/timestamp_ns";
        camera.link("received_timestamp_ns", other).unwrap();
    });
    let place = "/Video/Camera_3/observations/timestamp_ns";
    is_refused(
        &copy,
        &format!("{place}: {same} /Video/Camera_3/observations/received_timestamp_ns"),
    );
    // A group is no column, not even of the same camera.
    let copy = Copy::of("valid.h5").edit(|root| {
        let observations = root.at(CAMERA_3).at("observations");
        let settings = "/Video/Camera_3/settings";
        observations.link("settings", settings).unwrap();
    });
    is_refused(
        &copy,
        &format!("/Video/Camera_3/settings: {same} /Video/Camera_3/observations/settings"),
    );
}
