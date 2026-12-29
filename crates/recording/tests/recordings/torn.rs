//! An interruption between writes of the chunk index.

use crate::{
    edit::{CAMERA_1, Copy, Edit, Images},
    images::{
        ENTRY_BYTES, first_camera_chunk, first_camera_entries, first_camera_samples,
        second_camera_entries, without_chunk,
    },
    reading::{first_camera, second_camera},
};
use cam_recorder_recording::{OpenError, Playback, Recording, report::Report};
use std::fs;

fn unfinished() -> Copy {
    Copy::named("valid.h5", "take.incomplete.h5")
}

fn strict_readers(copy: &Copy) -> [Result<Recording, OpenError>; 2] {
    let published = copy.path.with_file_name("take.h5");
    fs::copy(&copy.path, &published).unwrap();
    [
        Recording::open_intact(&copy.path),
        Recording::open(&published),
    ]
}

#[test]
fn an_absent_entry_does_not_say_whether_the_image_was_written() {
    let copy = unfinished().patch(|bytes| {
        let entries = first_camera_entries(bytes);
        without_chunk(bytes, &entries, 4);
    });
    let text = Report::new(&copy.path).text();
    let error = copy.open().read_image(0, 4).unwrap_err().to_string();
    assert!(
        error.contains("stored image 4") && error.contains("index"),
        "{error}"
    );
    assert!(text.contains(&error) && !text.contains("never written"));
}

#[test]
fn uncompressed_data_cannot_be_distinguished_from_a_hole_or_old_data() {
    let copy = unfinished().edit(|root| {
        let layout = Images::new([5, 5, 7], [1, 5, 7], 1);
        let mut samples = first_camera_samples();
        // An unwritten chunk would have the same bytes, checksum included.
        samples[..35].fill(0);
        root.at(CAMERA_1)
            .images(&layout)
            .write_raw_bytes(&samples)
            .unwrap();
    });
    let recording = copy.open();
    for row in 0..5 {
        let error = recording.read_image(0, row).unwrap_err().to_string();
        assert!(error.contains("uncompressed"), "{error}");
        assert_eq!(
            recording.read_image(1, row).unwrap(),
            second_camera(row as usize)
        );
    }
    assert!(Report::new(&copy.path).text().contains("uncompressed"));
    for result in strict_readers(&copy) {
        assert_eq!(result.unwrap().read_image(0, 1).unwrap(), first_camera(1));
    }
}

#[test]
fn a_cut_inside_the_last_chunk_costs_only_its_image() {
    let copy = unfinished().patch(|bytes| {
        bytes.pop();
    });
    let recording = copy.open();
    assert_eq!(recording.read_image(1, 3).unwrap(), second_camera(3));
    assert!(recording.read_image(1, 4).is_err());
    let text = Report::new(&copy.path).text();
    assert!(text.contains("stored image 4, counted from 0"));
    assert!(text.contains("cut off"));
    for result in strict_readers(&copy) {
        assert!(result.err().unwrap().to_string().contains("cut off"));
    }
}

#[test]
fn a_leaf_with_a_zero_tail_keeps_its_complete_entries() {
    let copy = unfinished().patch(|bytes| {
        let entries = second_camera_entries(bytes);
        let end = entries[9] + ENTRY_BYTES + 40;
        bytes[entries[6] + 16..end].fill(0);
    });
    let recording = copy.open();
    for row in 0..5 {
        assert_eq!(
            recording.read_image(1, row).ok(),
            (row < 3).then(|| second_camera(row as usize))
        );
    }
    assert!(Report::new(&copy.path).text().contains("stored images 3-4"));
    for result in strict_readers(&copy) {
        assert!(matches!(
            result.unwrap().playback_including_unfinished(),
            Playback::Refused(_)
        ));
    }
}

const PAGE: usize = 4096;
const HEADER: usize = 24;
const KEY: usize = ENTRY_BYTES - 8;

/// Split the second camera's leaf into two at a frame boundary. Each
/// leaf straddles a page. The old root had only the first image.
fn split_root(source: &[u8], before_boundary: usize) -> (Vec<u8>, Vec<u8>) {
    let entries = second_camera_entries(source);
    assert_eq!(entries.len(), 8);
    let first = entries[0];
    let root = first - HEADER;
    let end = first + 8 * ENTRY_BYTES + KEY;
    let mut before = source.to_vec();
    let next = entries[2] + KEY;
    let data = u64::from_le_bytes(source[next..next + 8].try_into().unwrap());
    before.truncate(data as usize);
    before[40..48].copy_from_slice(&data.to_le_bytes());
    before[root + 6] = 2;
    before[entries[2]..end].fill(0);
    before[entries[2] + 8] = 1;

    let mut after = source.to_vec();
    after[root + 5] = 1;
    after[root + 6] = 2;
    after[first..end].fill(0);
    for (i, start) in [entries[0], entries[4]].into_iter().enumerate() {
        let boundary = after.len().next_multiple_of(PAGE) + PAGE;
        let leaf = boundary - HEADER - before_boundary;
        after.resize(leaf, 0);
        after.extend_from_slice(&source[root..first]);
        after[leaf + 6] = 4;
        after.extend_from_slice(&source[start..start + 4 * ENTRY_BYTES + KEY]);
        after.resize(leaf + HEADER + 64 * ENTRY_BYTES + KEY, 0);
        let entry = entries[i];
        after[entry..entry + KEY].copy_from_slice(&source[start..start + KEY]);
        after[entry + KEY..entry + ENTRY_BYTES].copy_from_slice(&(leaf as u64).to_le_bytes());
    }
    after[entries[2]..entries[2] + KEY].copy_from_slice(&source[end - KEY..end]);
    let length = after.len() as u64;
    after[40..48].copy_from_slice(&length.to_le_bytes());
    (before, after)
}

/// In the split tree, the first two stored images have two chunks
/// each in the first leaf. The fourth stored image follows a lost frame.
fn with_gap(damage: impl FnOnce(&mut [u8], usize, usize)) -> Copy {
    Copy::named("dropped-frame.h5", "take.incomplete.h5").patch(|bytes| {
        let root = second_camera_entries(bytes)[0];
        *bytes = split_root(bytes, 2 * ENTRY_BYTES).1;
        let child = bytes[root + KEY..root + ENTRY_BYTES].try_into().unwrap();
        let first = u64::from_le_bytes(child) as usize + HEADER;
        damage(bytes, root, first);
    })
}

#[test]
fn a_middle_gap_leaves_the_following_images_in_place() {
    for gap in [
        KEY..ENTRY_BYTES,
        0..4,
        0..KEY,
        0..ENTRY_BYTES,
        0..2 * ENTRY_BYTES,
    ] {
        let copy = with_gap(|bytes, _, first| {
            let at = if gap.end > ENTRY_BYTES {
                first
            } else {
                first + ENTRY_BYTES
            };
            bytes[at + gap.start..at + gap.end].fill(0);
        });
        let recording = copy.open();
        assert!(recording.read_image(1, 0).is_err());
        for (row, position) in [(1, 1), (2, 2), (3, 4)] {
            assert_eq!(
                recording.read_image(1, row).unwrap(),
                second_camera(position),
                "{gap:?}"
            );
        }
        assert_eq!(recording.read_image(0, 0).unwrap(), first_camera(0));
        assert!(
            Report::new(&copy.path)
                .text()
                .contains("index of the chunks is damaged")
        );
        for result in strict_readers(&copy) {
            assert!(result.unwrap().read_image(1, 1).is_err(), "{gap:?}");
        }
    }
}

#[test]
fn a_middle_gap_does_not_hide_the_next_subtree() {
    let copy = with_gap(|bytes, root, _| bytes[root + KEY..root + ENTRY_BYTES].fill(0));
    let recording = copy.open();
    assert!(recording.read_image(1, 0).is_err());
    assert!(recording.read_image(1, 1).is_err());
    assert_eq!(recording.read_image(1, 2).unwrap(), second_camera(2));
    assert_eq!(recording.read_image(1, 3).unwrap(), second_camera(4));
    for result in strict_readers(&copy) {
        assert!(result.unwrap().read_image(1, 2).is_err());
    }
}

#[test]
fn a_middle_gap_cannot_separate_competing_keys() {
    let copy = with_gap(|bytes, _, first| {
        // Both chunks claim the top of the second image. Neither wins,
        // even though the lower half of that image is intact.
        bytes[first + 8] = 1;
        bytes[first + ENTRY_BYTES..first + 2 * ENTRY_BYTES].fill(0);
    });
    let recording = copy.open();
    assert!(recording.read_image(1, 0).is_err());
    assert!(recording.read_image(1, 1).is_err());
    assert_eq!(recording.read_image(1, 3).unwrap(), second_camera(4));
}

#[test]
fn the_leaf_positions_survive_a_missing_closing_key_above_them() {
    let copy = Copy::named("dropped-frame.h5", "take.incomplete.h5").patch(|bytes| {
        let closing = second_camera_entries(bytes)[2];
        *bytes = split_root(bytes, 2 * ENTRY_BYTES).1;
        bytes[closing..closing + KEY].fill(0);
    });
    let recording = copy.open();
    assert_eq!(recording.read_image(1, 3).unwrap(), second_camera(4));
    assert!(
        Report::new(&copy.path)
            .text()
            .contains("index of the chunks is damaged")
    );
    assert!(
        Recording::open_intact(&copy.path)
            .unwrap()
            .read_image(1, 3)
            .is_err()
    );
}

#[test]
fn a_middle_gap_with_an_intact_position_still_conflicts_with_a_duplicate() {
    for missing in [0..4, KEY..ENTRY_BYTES] {
        let copy = with_gap(|bytes, _, first| {
            bytes[first + 8] = 1;
            let other = first + 2 * ENTRY_BYTES;
            bytes[other + missing.start..other + missing.end].fill(0);
        });
        let recording = copy.open();
        // Otherwise the first image supplies the top of the second.
        assert!(recording.read_image(1, 1).is_err(), "{missing:?}");
        assert_eq!(recording.read_image(1, 3).unwrap(), second_camera(4));
    }
}

#[test]
fn a_damaged_entry_still_rules_out_positions_in_the_wrong_order() {
    for missing in [0..4, KEY..ENTRY_BYTES] {
        for (moved, claimed) in [(1, 3), (3, 1)] {
            let copy = unfinished().patch(|bytes| {
                let entries = first_camera_entries(bytes);
                // Only the middle position still says that this image
                // would be on the wrong side of it.
                bytes[entries[moved] + 8] = claimed as u8;
                let middle = entries[2];
                bytes[middle + missing.start..middle + missing.end].fill(0);
                bytes[entries[claimed]..entries[claimed] + ENTRY_BYTES].fill(0);
            });
            let recording = copy.open();
            assert!(recording.read_image(0, claimed as u64).is_err());
            assert_eq!(recording.read_image(0, 4).unwrap(), first_camera(4));
        }
    }
}

#[test]
fn surviving_keys_must_leave_room_for_blank_slots() {
    for moved in [1, 3] {
        let copy = unfinished().patch(|bytes| {
            let entries = first_camera_entries(bytes);
            // The remaining positions still increase, but the wrong
            // image now claims the position of the blank entry.
            bytes[entries[2]..entries[3]].fill(0);
            bytes[entries[moved] + 8] = 2;
        });
        let recording = copy.open();
        assert!(recording.read_image(0, 2).is_err());
        assert_eq!(recording.read_image(0, 4).unwrap(), first_camera(4));
    }
}

#[test]
fn a_missing_size_cannot_hide_a_second_claim_on_the_same_pixels() {
    for (lost, other) in [(0, 2), (2, 0)] {
        let copy = unfinished().patch(|bytes| {
            let entries = first_camera_entries(bytes);
            // These images have equal compressed sizes. The checksum
            // cannot say which of the two owned the surviving address.
            let at = entries[lost];
            bytes[at..at + 4].fill(0);
            bytes.copy_within(at + KEY..at + ENTRY_BYTES, entries[other] + KEY);
        });
        let recording = copy.open();
        assert!(recording.read_image(0, lost as u64).is_err());
        assert!(recording.read_image(0, other as u64).is_err());
        assert_eq!(recording.read_image(0, 4).unwrap(), first_camera(4));
    }
}

#[test]
fn a_rejected_key_or_filter_mask_still_claims_its_pixels() {
    // The byte within an element must be zero and no filter may be
    // skipped. Check both beside a gap and without a torn neighbour.
    for field in [32, 4] {
        for gap in [1, 3] {
            let copy = unfinished().patch(|bytes| {
                let entries = first_camera_entries(bytes);
                let first = entries[0];
                bytes[first + field] = 1;
                bytes[entries[gap]..entries[gap] + ENTRY_BYTES].fill(0);
                bytes.copy_within(first + KEY..first + ENTRY_BYTES, entries[2] + KEY);
            });
            let recording = copy.open();
            assert!(recording.read_image(0, 0).is_err());
            assert!(recording.read_image(0, 2).is_err(), "{field} {gap}");
            assert_eq!(recording.read_image(0, 4).unwrap(), first_camera(4));
        }
    }
}

#[test]
fn gaps_in_a_sparse_leaf_need_room_between_their_neighbours() {
    // [1, blank, 2, 4] and [0, 2, blank, 3] fit in the dataset and
    // are ordered, but no position fits in the middle.
    for (absent, gap, moved, other, intact) in [(0, 1, 2, 1, 4), (4, 2, 1, 3, 0)] {
        let copy = unfinished().patch(|bytes| {
            let entries = first_camera_entries(bytes);
            without_chunk(bytes, &entries, absent);
            bytes[entries[gap]..entries[gap] + ENTRY_BYTES].fill(0);
            bytes[entries[moved] + 8] = 2;
        });
        let recording = copy.open();
        assert!(recording.read_image(0, 2).is_err());
        assert!(recording.read_image(0, other).is_err());
        assert_eq!(
            recording.read_image(0, intact).unwrap(),
            first_camera(intact as usize)
        );
    }
}

#[test]
fn a_blank_last_slot_needs_room_below_the_leaf_closing_key() {
    // Each exclusive bound leaves room for rows 0 through 3. Only
    // the first starts a chunk, and the last is not even aligned.
    for bound in [[4_u64, 0, 0, 0], [3, 5, 7, 1], [3, 0, 0, 1], [3, 1, 0, 0]] {
        for claimed in [2, 3] {
            let copy = unfinished().patch(|bytes| {
                let entries = first_camera_entries(bytes);
                bytes[entries[0] - HEADER + 6] = 4;
                for blank in [1, 3] {
                    bytes[entries[blank]..entries[blank] + ENTRY_BYTES].fill(0);
                }
                bytes[entries[2] + 8] = claimed;
                let end = entries[4];
                bytes[end + 8..end + KEY].copy_from_slice(&bound.map(u64::to_le_bytes).concat());
            });
            let recording = copy.open();
            assert!(recording.read_image(0, 3).is_err(), "{bound:?}");
            if claimed == 2 {
                assert_eq!(recording.read_image(0, 2).unwrap(), first_camera(2));
            }
            assert_eq!(recording.read_image(1, 4).unwrap(), second_camera(4));
        }
    }
}

#[test]
fn a_missing_size_also_disputes_an_address_in_another_camera() {
    for (lost, visible, row) in [(0, 1, 1), (1, 0, 2)] {
        let copy = unfinished().patch(|bytes| {
            let entries = [first_camera_entries(bytes), second_camera_entries(bytes)];
            let gap = entries[visible][1];
            let after = entries[visible][2];
            let other = entries[lost][2];
            bytes[gap..gap + ENTRY_BYTES].fill(0);
            bytes[other..other + 4].fill(0);
            // The chunk beyond the gap decodes perfectly, but its
            // address is the only one that survived for both cameras.
            bytes.copy_within(after + KEY..after + ENTRY_BYTES, other + KEY);
        });
        let recording = copy.open();
        assert!(recording.read_image(visible, row).is_err());
        assert_eq!(recording.read_image(0, 4).unwrap(), first_camera(4));
        assert_eq!(recording.read_image(1, 4).unwrap(), second_camera(4));
    }
}

#[test]
fn a_missing_address_cannot_hide_a_second_claim_on_the_first_image() {
    let copy = unfinished().patch(|bytes| {
        let entries = first_camera_entries(bytes);
        bytes[entries[2] + 8] = 0;
        bytes[entries[2] + KEY..entries[3]].fill(0);
    });
    let recording = copy.open();
    assert!(recording.read_image(0, 0).is_err());
    assert_eq!(recording.read_image(0, 4).unwrap(), first_camera(4));
}

#[test]
fn a_missing_parent_entry_cannot_extend_the_previous_subtree() {
    for missing in [KEY..ENTRY_BYTES, 0..ENTRY_BYTES] {
        let copy = with_gap(|bytes, root, _| {
            let second = root + ENTRY_BYTES;
            let gap = second + ENTRY_BYTES;
            let child = bytes[second + KEY..gap].try_into().unwrap();
            let leaf = u64::from_le_bytes(child) as usize;
            let first = leaf + HEADER;
            // Put the last image in a missing third subtree. The previous
            // leaf still holds its own pixels but claims the last position.
            bytes[root - HEADER + 6] = 3;
            bytes.copy_within(gap..gap + KEY, gap + ENTRY_BYTES);
            bytes.copy_within(first + 2 * ENTRY_BYTES..first + 3 * ENTRY_BYTES, gap);
            bytes[gap + missing.start..gap + missing.end].fill(0);
            bytes[leaf + 6] = 2;
            bytes[first + 8] = 3;
            bytes[first + ENTRY_BYTES + 8] = 3;
            bytes.copy_within(
                first + 4 * ENTRY_BYTES..first + 4 * ENTRY_BYTES + KEY,
                first + 2 * ENTRY_BYTES,
            );
        });
        let recording = copy.open();
        assert!(recording.read_image(1, 3).is_err(), "{missing:?}");
        assert_eq!(recording.read_image(1, 1).unwrap(), second_camera(1));
    }
}

#[test]
fn interrupted_index_updates_never_move_or_change_an_image() {
    use proptest::{prelude::Rng, test_runner::TestRunner};
    let copy = Copy::named("dropped-frame.h5", "take.incomplete.h5");
    let source = copy.open();
    let Playback::Ready(expected) = source.playback_including_unfinished().clone() else {
        panic!("no timeline")
    };
    let ids = source
        .contents()
        .cameras
        .iter()
        .map(|camera| camera.frame_ids.clone())
        .collect::<Vec<_>>();
    let observations =
        [0, 1].map(|camera| source.observed_frames(camera, "sdk-dma-transfer").unwrap());
    drop(source);
    let file = fs::read(&copy.path).unwrap();
    let (mut before, after) = split_root(&file, 2 * ENTRY_BYTES);
    for (state, last) in [(&before, 0), (&after, 3)] {
        fs::write(&copy.path, state).unwrap();
        let recording = Recording::open_intact(&copy.path).unwrap();
        assert!(recording.read_image(1, last).is_ok());
        assert!(recording.read_image(1, last + 1).is_err());
    }
    let old_len = before.len();
    // Vary where the write can stop, including inside keys and addresses.
    let updates = (0..ENTRY_BYTES)
        .map(|i| split_root(&file, 2 * ENTRY_BYTES - i).1)
        .collect::<Vec<_>>();
    before.resize(updates.iter().map(Vec::len).max().unwrap(), 0);

    let mut runner = TestRunner::deterministic();
    let cases = runner.config().cases.max(512);
    let random = runner.rng();
    let mut recovered = 0;
    for case in 0..cases {
        let unit = [512, PAGE][case as usize % 2];
        let mut bytes = updates[random.next_u64() as usize % updates.len()].clone();
        for (page, old) in bytes.chunks_mut(unit).zip(before.chunks(unit)) {
            if random.next_u64().is_multiple_of(3) {
                page.copy_from_slice(&old[..page.len()]);
            }
        }
        if case % 4 >= 2 {
            bytes.truncate(old_len + random.next_u64() as usize % (bytes.len() - old_len));
        }
        fs::write(&copy.path, bytes).unwrap();
        let recording = copy.open();
        // An old pointer under a new root can make two indexes overlap.
        let playable = match recording.playback_including_unfinished() {
            Playback::Ready(timeline) => {
                assert_eq!(timeline, &expected, "case {case}");
                true
            }
            Playback::Refused(_) => false,
            other => panic!("case {case}: {other:?}"),
        };
        for (camera, frames) in observations.iter().enumerate() {
            assert_eq!(
                recording
                    .observed_frames(camera, "sdk-dma-transfer")
                    .unwrap(),
                *frames
            );
            assert_eq!(recording.contents().cameras[camera].frame_ids, ids[camera]);
            for (position, frame) in frames.iter().enumerate() {
                let Some(row) = frame.image else { continue };
                let image = recording.read_image(camera, row);
                if !playable {
                    assert!(image.is_err());
                } else if camera == 0 {
                    assert_eq!(image.unwrap(), first_camera(position));
                } else if let Ok(image) = image {
                    assert_eq!(image, second_camera(position), "case {case} row {row}");
                    recovered += usize::from(row > 0);
                }
            }
        }
    }
    assert!(recovered > 0);
    eprintln!("{cases} states, {recovered} images beyond the old index");
}

#[test]
fn a_cut_through_a_leaf_does_not_supply_the_rest_of_an_address() {
    let copy = Copy::named("dropped-frame.h5", "take.incomplete.h5").patch(|bytes| {
        let pointer = second_camera_entries(bytes)[1] + KEY;
        *bytes = split_root(bytes, 2 * ENTRY_BYTES).1;
        let leaf = u64::from_le_bytes(bytes[pointer..pointer + 8].try_into().unwrap());
        // All significant address bytes are there, but not the whole field.
        bytes.truncate(leaf as usize + HEADER + 4 * ENTRY_BYTES - 1);
    });
    let recording = copy.open();
    assert_eq!(recording.read_image(1, 2).unwrap(), second_camera(2));
    assert!(recording.read_image(1, 3).is_err());
    assert!(Report::new(&copy.path).text().contains("stored image 3,"));
}

#[test]
fn a_fixed_array_also_names_the_image_that_was_cut_off() {
    use rust_hdf5::format::checksum::checksum_metadata;
    let copy = Copy::named("valid-latest.h5", "take.incomplete.h5").patch(|bytes| {
        // Put the first camera's last chunk at EOF. The array and the
        // superblock of this HDF5 version each have a checksum.
        let array = bytes.windows(4).position(|part| part == b"FADB").unwrap();
        let entry = array + 14 + 4 * 20;
        let address = u64::from_le_bytes(bytes[entry..entry + 8].try_into().unwrap()) as usize;
        let size = u64::from_le_bytes(bytes[entry + 8..entry + 16].try_into().unwrap()) as usize;
        let tail = bytes.len() as u64;
        bytes.extend_from_within(address..address + size);
        bytes[entry..entry + 8].copy_from_slice(&tail.to_le_bytes());
        let end = bytes.len() as u64;
        bytes[28..36].copy_from_slice(&end.to_le_bytes());
        for range in [array..entry + 20, 0..44] {
            let at = range.end;
            let sum = checksum_metadata(&bytes[range]);
            bytes[at..at + 4].copy_from_slice(&sum.to_le_bytes());
        }
    });
    assert_eq!(copy.open().read_image(0, 4).unwrap(), first_camera(4));
    let copy = copy.patch(|bytes| {
        bytes.pop();
    });
    let recording = copy.open();
    assert_eq!(recording.read_image(0, 3).unwrap(), first_camera(3));
    assert!(recording.read_image(0, 4).is_err());
    assert!(Report::new(&copy.path).text().contains("stored image 4,"));
}

#[test]
fn the_low_bytes_of_a_torn_address_can_point_at_another_valid_image() {
    let mut boundary = 0;
    let copy = unfinished().patch(|bytes| {
        let entries = first_camera_entries(bytes);
        let root = entries[0] - HEADER;
        let old = (root as u64).to_le_bytes();
        let pointer = bytes.windows(8).position(|part| part == old).unwrap();
        // Images 0 and 2 have equal compressed sizes. Put image 2 exactly
        // 64 KiB after image 0, whose index entry did not reach disk.
        let zero = first_camera_chunk(bytes, 0);
        let two = first_camera_chunk(bytes, 2);
        assert_eq!(zero.len(), two.len());
        let moved = zero.start + 65536;
        bytes.resize(moved, 0);
        bytes.extend_from_within(two);
        bytes[entries[2] + KEY..entries[3]].copy_from_slice(&(moved as u64).to_le_bytes());
        without_chunk(bytes, &entries, 0);
        boundary = bytes.len().next_multiple_of(PAGE) + PAGE;
        let leaf = boundary - HEADER - ENTRY_BYTES - KEY - 2;
        bytes.resize(leaf, 0);
        bytes.extend_from_within(root..root + HEADER + 64 * ENTRY_BYTES + KEY);
        bytes[pointer..pointer + 8].copy_from_slice(&(leaf as u64).to_le_bytes());
        let length = bytes.len() as u64;
        bytes[40..48].copy_from_slice(&length.to_le_bytes());
    });
    assert_eq!(copy.open().read_image(0, 2).unwrap(), first_camera(2));
    // A surviving later image does not make the torn address on
    // either edge of a missing entry trustworthy.
    let original = fs::read(&copy.path).unwrap();
    let next = boundary + 6;
    for (gap, row) in [(next - 2 * ENTRY_BYTES, 1), (next, 3)] {
        for missing in [0..4, KEY..ENTRY_BYTES, 0..KEY, 0..ENTRY_BYTES] {
            let mut bytes = original.clone();
            bytes[boundary..next].fill(0);
            bytes[gap + missing.start..gap + missing.end].fill(0);
            fs::write(&copy.path, bytes).unwrap();
            let recording = copy.open();
            assert!(recording.read_image(0, row).is_err());
            assert!(
                recording.read_image(0, 2).is_err(),
                "row {row}, {missing:?}"
            );
            let other = 4 - row;
            assert_eq!(
                recording.read_image(0, other).unwrap(),
                first_camera(other as usize)
            );
            assert_eq!(recording.read_image(0, 4).unwrap(), first_camera(4));
        }
    }
    let copy = copy.patch(|bytes| bytes[boundary..].fill(0));
    let recording = copy.open();
    assert_eq!(recording.read_image(0, 1).unwrap(), first_camera(1));
    assert!(recording.read_image(0, 2).is_err());
}
