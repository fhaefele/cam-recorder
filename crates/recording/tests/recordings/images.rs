//! Which bytes of the file become an image.

use crate::{
    edit::{CAMERA_1, CAMERA_3, Copy, Edit, Images},
    reading::{first_camera, sample, second_camera, timeline},
};
use cam_recorder_model::PixelFormat;
use cam_recorder_recording::{ImageBuffer, Playback, Samples, report::Report};

/// An entry of a chunk index has the stored size, the skipped filters, four
/// offsets in the dataset and the address of the chunk.
pub const ENTRY_BYTES: usize = 48;

/// Where the entries of a camera start.
fn index_entries(bytes: &[u8], lines: u64) -> Vec<usize> {
    let is_index = |&node: &usize| {
        let second = node + 24 + ENTRY_BYTES;
        bytes[node..].starts_with(b"TREE\x01") && {
            let entry = &bytes[second..][..ENTRY_BYTES];
            // The two cameras differ in what follows the first chunk.
            u64::from_le_bytes(entry[16..24].try_into().unwrap()) == lines
        }
    };
    let node = (0..bytes.len() - 128).find(is_index).unwrap();
    let count = u16::from_le_bytes([bytes[node + 6], bytes[node + 7]]);
    let entries = (0..count.into()).map(|index| node + 24 + index * ENTRY_BYTES);
    entries.collect()
}

pub fn first_camera_entries(bytes: &[u8]) -> Vec<usize> {
    index_entries(bytes, 0)
}

/// Where a chunk of the first camera is, which has one for every image.
pub fn first_camera_chunk(bytes: &[u8], image: usize) -> std::ops::Range<usize> {
    let entry = first_camera_entries(bytes)[image];
    let stored = u32::from_le_bytes(bytes[entry..][..4].try_into().unwrap()) as usize;
    let address = u64::from_le_bytes(bytes[entry + 40..][..8].try_into().unwrap()) as usize;
    address..address + stored
}

/// Its images have two chunks of 256 and 44 lines.
pub fn second_camera_entries(bytes: &[u8]) -> Vec<usize> {
    index_entries(bytes, 256)
}

pub fn is_refused(copy: &Copy, problem: &str) {
    let recording = copy.open();
    let problems = copy.problems();
    assert!(problems.iter().any(|p| p == problem), "{problems:#?}");
    assert!(matches!(recording.playback(), Playback::Refused(_)));
}

/// The index has no checksum in the files of the Python recorder.
#[test]
fn a_flipped_bit_in_the_index_never_shows_another_image() {
    let frame_of_entry_2 = Copy::of("valid.h5").patch(|bytes| {
        let entry = first_camera_entries(bytes)[2];
        bytes[entry + 8] ^= 1 << 1;
    });
    is_refused(
        &frame_of_entry_2,
        "/Video/Camera_1/images: the index of the chunks is damaged",
    );
    assert!(frame_of_entry_2.open().read_image(0, 0).is_err());

    let skipped_shuffle = Copy::of("valid.h5").patch(|bytes| {
        let entry = second_camera_entries(bytes)[4];
        bytes[entry + 4] ^= 1;
    });
    is_refused(
        &skipped_shuffle,
        "/Video/Camera_3/images: a chunk was stored without all of its filters",
    );

    let other_address = Copy::of("valid.h5").patch(|bytes| {
        let entries = second_camera_entries(bytes);
        let address = bytes[entries[3] + 40..][..8].to_vec();
        bytes[entries[5] + 40..][..8].copy_from_slice(&address);
    });
    is_refused(
        &other_address,
        "/Video: two images share a part of the file",
    );
}

/// Its checksum is right, but it is not the image that was asked for.
#[test]
fn an_image_that_is_in_the_file_twice_is_never_returned() {
    let copy = Copy::of("valid.h5").patch(|bytes| {
        let entries = first_camera_entries(bytes);
        bytes.copy_within(entries[0] + 40..entries[0] + 48, entries[2] + 40);
    });
    let recording = copy.open();
    assert!(matches!(recording.playback(), Playback::Refused(_)));
    for camera in 0..2 {
        for image in 0..5 {
            let error = recording.read_image(camera, image).unwrap_err();
            let problem = "/Video: two images share a part of the file";
            assert_eq!(error.to_string(), problem);
        }
    }
}

/// Every single bit of two neighbours in both indexes. Either all images are
/// right, or no image is shown.
#[test]
fn no_flipped_bit_in_an_index_changes_an_image_unnoticed() {
    let copy = Copy::of("valid.h5");
    let valid = std::fs::read(&copy.path).unwrap();
    let mut entries = first_camera_entries(&valid)[1..3].to_vec();
    entries.extend(&second_camera_entries(&valid)[4..6]);
    let mut unchanged = 0;
    for bit in entries
        .iter()
        .flat_map(|&entry| entry * 8..(entry + 48) * 8)
    {
        let mut bytes = valid.clone();
        bytes[bit / 8] ^= 1 << (bit % 8);
        std::fs::write(&copy.path, bytes).unwrap();
        let recording = copy.open();
        unchanged += usize::from(matches!(recording.playback(), Playback::Ready(_)));
        for frame in 0..5 {
            for (camera, expected) in [first_camera(frame), second_camera(frame)]
                .into_iter()
                .enumerate()
            {
                // A wrong size only shows in the checksum.
                if let Ok(samples) = recording.read_image(camera, frame as u64) {
                    assert_eq!(samples, expected, "bit {bit}, camera {camera}");
                }
            }
        }
    }
    assert!(unchanged > 0);
}

const NEVER_WRITTEN: &str = "counted from 0, or a part of it was never written";

/// Takes the entry of one chunk out of the index.
pub fn without_chunk(bytes: &mut [u8], entries: &[usize], removed: usize) {
    let (Some(&first), Some(&last)) = (entries.first(), entries.last()) else {
        panic!("no entries");
    };
    // A key without a chunk follows the last entry.
    let end = last + 2 * ENTRY_BYTES - 8;
    bytes.copy_within(entries[removed] + ENTRY_BYTES..end, entries[removed]);
    bytes[first - 24 + 6] -= 1;
}

#[test]
fn an_image_that_was_never_written_fails_alone() {
    for name in ["valid.h5", "dropped-frame.h5"] {
        for missing in 0..5 {
            let copy = Copy::of(name).patch(|bytes| {
                let entries = first_camera_entries(bytes);
                without_chunk(bytes, &entries, missing);
            });
            let problem = format!("stored image {missing}, {NEVER_WRITTEN}");
            assert_eq!(
                copy.problems(),
                [format!("/Video/Camera_1/images: {problem}")]
            );
            assert!(Report::new(&copy.path).has_errors());

            let recording = copy.open();
            for position in 0..5 {
                let read = |camera| {
                    let image = timeline(&recording).image(camera, position)?;
                    Some(recording.read_image(camera, image))
                };
                let position = position as usize;
                let first = read(0).unwrap();
                if position == missing {
                    assert_eq!(first.unwrap_err().to_string(), problem);
                } else {
                    assert_eq!(first.unwrap(), first_camera(position));
                }
                if let Some(second) = read(1) {
                    assert_eq!(second.unwrap(), second_camera(position));
                }
            }
        }
    }
}

#[test]
fn an_image_that_was_partly_written_is_missing() {
    for part in [6, 7] {
        let copy = Copy::of("valid.h5").patch(|bytes| {
            let entries = second_camera_entries(bytes);
            without_chunk(bytes, &entries, part);
        });
        let problem = format!("stored image 3, {NEVER_WRITTEN}");
        assert_eq!(
            copy.problems(),
            [format!("/Video/Camera_3/images: {problem}")]
        );
        let recording = copy.open();
        for frame in 0..5 {
            let image = recording.read_image(1, frame as u64);
            if frame == 3 {
                assert_eq!(image.unwrap_err().to_string(), problem);
            } else {
                assert_eq!(image.unwrap(), second_camera(frame));
            }
        }
    }
}

/// Such images look black in other readers.
#[test]
fn images_of_which_nothing_was_written_all_fail() {
    let never_written = Copy::of("valid.h5").edit(|root| {
        let layout = Images::new([5, 5, 7], [1, 5, 7], 1);
        root.at(CAMERA_1).images(&layout);
    });
    assert_eq!(
        never_written.problems(),
        [
            "/Video/Camera_1/images: stored images 0-4, counted from 0, or parts of them were never written"
        ]
    );
    let recording = never_written.open();
    for frame in 0..5 {
        assert!(recording.read_image(0, frame as u64).is_err());
        let second = recording.read_image(1, frame as u64).unwrap();
        assert_eq!(second, second_camera(frame));
    }

    let without_chunks = Copy::of("valid.h5").edit(|root| {
        let camera = root.at(CAMERA_1);
        camera.delete_link("images").unwrap();
        let images = camera.new_dataset::<u8>().shape([5, 5, 7]);
        images.create("images").unwrap();
    });
    is_refused(
        &without_chunks,
        "/Video/Camera_1/images: images that are not stored in chunks are not supported",
    );
}

#[test]
fn a_missing_chunk_can_belong_to_several_images() {
    let copy = Copy::of("valid.h5").edit(|root| {
        let layout = Images::new([5, 5, 7], [2, 5, 7], 1);
        let images = root.at(CAMERA_1).images(&layout);
        let second = &first_camera_samples()[2 * 35..4 * 35];
        images.write_chunk_at(&[1, 0, 0], second).unwrap();
    });
    assert_eq!(
        copy.problems(),
        [
            "/Video/Camera_1/images: stored images 0-1, 4, counted from 0, or parts of them were never written"
        ]
    );
    let recording = copy.open();
    for frame in 0..5 {
        let image = recording.read_image(0, frame as u64);
        let expected = [2, 3].contains(&frame).then(|| first_camera(frame));
        assert_eq!(image.ok(), expected);
    }
}

/// The limit is for all cameras together. A list that turns out to be damaged
/// at its end took as long as a good one.
#[test]
fn chunks_of_all_cameras_are_counted() {
    let with = |write_last: bool| {
        Copy::of("valid.h5").edit(|root| {
            let layout = Images::new([1024, 64, 64], [1, 1, 1], 1);
            let images = root.at(CAMERA_1).images(&layout);
            if write_last {
                images.write_chunk_at(&[1023, 63, 63], &[1]).unwrap();
            }
        })
    };
    let never_written = with(false);
    let damaged = with(true).patch(|bytes| {
        // The skipped filters of the last chunk.
        let offsets = [1023_u64, 63, 63, 0].map(u64::to_le_bytes).concat();
        let entry = bytes.windows(32).position(|part| part == offsets);
        bytes[entry.unwrap() - 4] = 1;
    });
    let of_first = [
        "stored images 0-1023, counted from 0, or parts of them were never written",
        "a chunk was stored without all of its filters",
    ];
    for (copy, of_first) in [never_written, damaged].into_iter().zip(of_first) {
        is_refused(&copy, &format!("/Video/Camera_1/images: {of_first}"));
        let of_second = "/Video/Camera_3/images: the images have too many chunks";
        is_refused(&copy, of_second);
    }
}

#[test]
fn two_indexes_cannot_share_even_the_unused_space_of_a_node() {
    let copy = Copy::of("valid.h5").patch(|bytes| {
        let first = first_camera_entries(bytes)[0] - 24;
        let second = second_camera_entries(bytes)[0] - 24;
        let address = (second as u64).to_le_bytes();
        let pointer = bytes.windows(8).position(|part| part == address).unwrap();
        let moved = first + 512;
        bytes.copy_within(second..second + 24 + 10 * ENTRY_BYTES + 40, moved);
        bytes[pointer..][..8].copy_from_slice(&(moved as u64).to_le_bytes());
    });
    is_refused(
        &copy,
        "/Video: two indexes of images share a part of the file",
    );
}

/// A chunk of zeros has the checksum zero, and an index has many zeros.
#[test]
fn an_index_does_not_become_an_image() {
    let small_chunks = || {
        Copy::of("valid.h5").edit(|root| {
            let layout = Images::new([5, 5, 7], [1, 1, 7], 1);
            let images = root.at(CAMERA_1).images(&layout);
            images.write_raw_bytes(&first_camera_samples()).unwrap();
        })
    };
    assert_eq!(small_chunks().problems(), [""; 0]);
    // The offsets of the first chunk, and what is left of the block after the 25
    // chunks.
    for place in [4, 30 * ENTRY_BYTES] {
        let copy = small_chunks().patch(|bytes| {
            let entry = index_entries(bytes, 1)[0];
            assert_eq!(bytes[entry + place..][..11], [0; 11]);
            let address = (entry + place) as u64;
            bytes[entry + 40..][..8].copy_from_slice(&address.to_le_bytes());
        });
        let problem = "/Video: an image shares a part of the file with an index of images";
        is_refused(&copy, problem);
        assert!(copy.open().read_image(0, 0).is_err());
    }
}

pub fn first_camera_samples() -> Vec<u8> {
    let samples = (0..5 * 5 * 7).map(|i| sample(0, i / 35, i % 35 / 7, i % 7, 8) as u8);
    samples.collect()
}

#[test]
fn comparing_strips_covers_the_last_row_and_keeps_the_buffer_reusable() {
    let source = first_camera_samples();
    let mut buffer = ImageBuffer::default();
    for width in [7, 4] {
        let copy = Copy::of("valid.h5").edit(|root| {
            let layout = Images::new([5, 5, 7], [2, 3, width], 1);
            root.at(CAMERA_1)
                .images(&layout)
                .write_raw_bytes(&source)
                .unwrap();
        });
        let recording = copy.open();
        for frame in [1, 4, 0] {
            let mut seen = Vec::new();
            let shape = (7, 5, PixelFormat::Mono8);
            let equal = recording
                .matches_image(0, frame, shape, &mut buffer, |rows, target| {
                    let start = frame as usize * 35 + rows.start * 7;
                    target.copy_from_slice(&source[start..start + target.len()]);
                    seen.push(rows);
                })
                .unwrap();
            assert!(equal);
            if width == 7 {
                assert_eq!(seen, [0..3, 3..5]);
            }
            assert_eq!(
                recording.read_image_into(0, frame, &mut buffer).unwrap(),
                &first_camera(frame as usize)
            );
        }
    }
}

#[test]
fn a_mismatch_does_not_hide_a_damaged_last_strip() {
    let copy = Copy::of("valid.h5")
        .edit(|root| {
            let layout = Images::new([5, 5, 7], [1, 3, 7], 1);
            root.at(CAMERA_1)
                .images(&layout)
                .write_raw_bytes(&first_camera_samples())
                .unwrap();
        })
        .patch(|bytes| {
            let entry = index_entries(bytes, 3)[1];
            let address = u64::from_le_bytes(bytes[entry + 40..][..8].try_into().unwrap());
            bytes[address as usize] ^= 1;
        });
    let recording = copy.open();
    let error = recording
        .matches_image(
            0,
            0,
            (7, 5, PixelFormat::Mono8),
            &mut ImageBuffer::default(),
            |_, target| target.fill(0),
        )
        .unwrap_err();
    assert!(error.to_string().contains("checksum"), "{error}");
    assert_eq!(recording.read_image(0, 0).unwrap_err(), error);
}

/// Every recorder writes checksums. Without them, damaged samples would be
/// shown.
#[test]
fn images_without_checksums_are_refused() {
    let copy = Copy::of("valid.h5").edit(|root| {
        let mut layout = Images::new([5, 5, 7], [1, 5, 7], 1);
        layout.filters.pop();
        root.at(CAMERA_1)
            .images(&layout)
            .write_raw_bytes(&first_camera_samples())
            .unwrap();
    });
    is_refused(
        &copy,
        "/Video/Camera_1/images: images without checksums are not supported",
    );
}

/// The recorder has whole lines and one image in every chunk.
#[test]
fn chunks_can_have_several_images_and_parts_of_lines() {
    let copy = Copy::of("valid.h5").edit(|root| {
        let layout = Images::new([5, 5, 7], [2, 3, 4], 1);
        root.at(CAMERA_1)
            .images(&layout)
            .write_raw_bytes(&first_camera_samples())
            .unwrap();
    });
    assert_eq!(copy.problems(), [""; 0]);
    let recording = copy.open();
    assert_eq!(recording.chunk_bytes(0), Some(2 * 3 * 4));
    assert_eq!(recording.chunk_bytes(2), None);
    for frame in 0..5 {
        let image = recording.read_image(0, frame as u64).unwrap();
        assert_eq!(image, first_camera(frame));
    }
}

/// No checksum covers the type of the samples, and these are so dark that both
/// orders of their bytes give 12 bits.
#[test]
fn a_changed_byte_order_does_not_change_the_samples() {
    let copy = Copy::of("bare.h5");
    let dark = |value: u16| (value % 15) + 1;
    let first = (0..6).map(|i| dark(sample(0, 0, i / 3, i % 3, 12)));
    let first = Samples::Sixteen(first.collect());
    assert_eq!(copy.open().read_image(0, 0).unwrap(), first);
    let copy = copy.patch(|bytes| {
        // An unsigned number of two bytes, all of them used.
        let datatype = [0x10, 0, 0, 0, 2, 0, 0, 0, 0, 0, 16, 0];
        let mut parts = bytes.windows(datatype.len());
        let datatype = parts.position(|part| part == datatype).unwrap();
        bytes[datatype + 1] ^= 1;
    });
    is_refused(
        &copy,
        "/Video/Camera_1/images: unsupported native grayscale pixel dtype",
    );
    assert!(copy.open().read_image(0, 0).is_err());
}

/// The Python recorder takes every chunk that fits into an image.
#[test]
fn a_chunk_can_be_a_single_sample() {
    let samples: Vec<_> = (0..3 * 65 * 65).map(|i| (i % 251) as u8).collect();
    let copy = Copy::of("bare.h5").edit(|root| {
        let layout = Images::new([3, 65, 65], [1, 1, 1], 1);
        let camera = root.at(CAMERA_1);
        camera.images(&layout).write_raw_bytes(&samples).unwrap();
        let settings = camera.at("settings");
        settings.text("pixel_format", "Mono8");
        settings.number("bit_depth", 8);
        settings
            .set_attr_array_numeric("roi", &[16_i64, 8, 65, 65])
            .unwrap();
        settings
            .set_attr_array_numeric("image_shape", &[65_i64, 65])
            .unwrap();
    });
    assert_eq!(copy.problems(), [""; 0]);
    let recording = copy.open();
    for (image, expected) in (0..).zip(samples.chunks(65 * 65)) {
        let read = recording.read_image(0, image).unwrap();
        assert_eq!(read, Samples::Eight(expected.to_vec()));
    }
}

/// As from a writer that swaps bytes, or damage that a checksum covers.
#[test]
fn samples_above_the_bit_depth_are_refused() {
    let with = |samples: Vec<u8>| {
        Copy::of("valid.h5").edit(|root| {
            let layout = Images::new([5, 300, 4], [1, 256, 4], 2);
            root.at(CAMERA_3)
                .images(&layout)
                .write_raw_bytes(&samples)
                .unwrap();
        })
    };
    let samples = (0..5 * 300 * 4).map(|i| sample(1, i / 1200, i % 1200 / 4, i % 4, 12));
    let swapped = with(samples.flat_map(u16::to_be_bytes).collect());
    let mut one_sample = vec![0; 5 * 300 * 4 * 2];
    one_sample[2 * 1200 * 2 + 1198 * 2 + 1] = 0x10;
    let one_sample = with(one_sample);
    for copy in [swapped, one_sample] {
        let recording = copy.open();
        let error = recording.read_image(1, 2).unwrap_err();
        let mut buffer = ImageBuffer::default();
        let compared =
            recording.matches_image(1, 2, (4, 300, PixelFormat::Mono12), &mut buffer, |_, _| {
                panic!("out-of-range samples")
            });
        assert_eq!(compared.unwrap_err(), error);
        assert_eq!(
            error.to_string(),
            "the image has samples with more than 12 bits"
        );
    }

    let mut largest = vec![0; 5 * 300 * 4 * 2];
    largest[..2].copy_from_slice(&4095_u16.to_le_bytes());
    let Samples::Sixteen(samples) = with(largest).open().read_image(1, 0).unwrap() else {
        panic!("one byte per sample");
    };
    assert_eq!(samples[..2], [4095, 0]);
}

#[test]
fn an_image_needs_the_pixel_format_that_was_stored() {
    let copy = Copy::of("valid.h5").edit(|root| {
        let settings = root.at(CAMERA_3).at("settings");
        settings.text("pixel_format", "Mono8");
    });
    let error = copy.open().read_image(1, 0).unwrap_err();
    assert_eq!(
        error.to_string(),
        "Camera_3: image shape/pixel format contradict camera settings"
    );
}

#[test]
fn a_damaged_tree_only_costs_the_unreachable_images_of_an_unfinished_file() {
    let copy = Copy::named("valid.h5", "take.incomplete.h5").patch(|bytes| {
        let entries = second_camera_entries(bytes);
        bytes[entries[4] + 40..][..8].fill(0xff);
    });
    let recording = copy.open();
    assert!(!recording.is_published());
    let report = Report::new(&copy.path);
    assert!(report.has_errors());
    let text = report.text();
    assert!(text.contains("not published"));
    assert!(text.contains("Camera_3/images: the index of the chunks is damaged"));
    assert!(text.contains("stored image 2, counted from 0"));
    for row in 0..5 {
        assert_eq!(
            recording.read_image(0, row).unwrap(),
            first_camera(row as usize)
        );
        let other = recording.read_image(1, row);
        if row == 2 {
            assert!(other.unwrap_err().to_string().contains("index"));
        } else {
            assert_eq!(other.unwrap(), second_camera(row as usize));
        }
    }
    let final_name = copy.path.with_file_name("take.h5");
    std::fs::copy(&copy.path, &final_name).unwrap();
    let recording = cam_recorder_recording::Recording::open(&final_name).unwrap();
    assert!(matches!(recording.playback(), Playback::Refused(_)));
    assert!(recording.read_image(0, 0).is_err());
}

#[test]
fn competing_keys_leave_a_hole_without_moving_the_next_image() {
    let copy = Copy::named("valid.h5", "take.incomplete.h5").patch(|bytes| {
        let entries = first_camera_entries(bytes);
        bytes[entries[2] + 8] = 3;
    });
    let recording = copy.open();
    assert!(matches!(
        recording.playback_including_unfinished(),
        Playback::Ready(_)
    ));
    for row in 0..5 {
        let image = recording.read_image(0, row);
        if matches!(row, 2 | 3) {
            assert!(image.is_err());
        } else {
            assert_eq!(image.unwrap(), first_camera(row as usize));
        }
        assert_eq!(
            recording.read_image(1, row).unwrap(),
            second_camera(row as usize)
        );
    }
}

#[cfg(unix)]
#[test]
fn an_alias_cannot_enable_index_recovery_on_a_final_file() {
    let copy = Copy::of("valid.h5").patch(|bytes| {
        let entries = second_camera_entries(bytes);
        bytes[entries[4] + 40..][..8].fill(0xff);
    });
    let link = copy.path.with_file_name("take.incomplete.h5");
    std::os::unix::fs::symlink(&copy.path, &link).unwrap();
    let recording = cam_recorder_recording::Recording::open(&link).unwrap();
    assert!(recording.read_image(0, 0).is_err());
    assert!(matches!(
        recording.playback_including_unfinished(),
        Playback::Unpublished(_)
    ));
}
