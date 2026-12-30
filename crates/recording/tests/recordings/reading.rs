use crate::edit::{CAMERA_1, CAMERA_3, Copy, Edit, RECORDING, fixture};
use cam_recorder_model::{Orientation, PixelFormat};
use cam_recorder_recording::{CompletionState, Contents, Playback, Recording, Samples, Timeline};
use rust_hdf5::H5Group;

/// The formula of `make_fixtures.py`.
pub fn sample(camera: usize, frame: usize, row: usize, column: usize, bits: u32) -> u16 {
    let value = (1 + camera) * 616 + frame * 131 + row * 17 + column * 3;
    (value % (1 << bits)) as u16
}

pub fn first_camera(frame: usize) -> Samples {
    let samples = (0..5 * 7).map(|i| sample(0, frame, i / 7, i % 7, 8) as u8);
    Samples::Eight(samples.collect())
}

pub fn second_camera(frame: usize) -> Samples {
    let samples = (0..300 * 4).map(|i| sample(1, frame, i / 4, i % 4, 12));
    Samples::Sixteen(samples.collect())
}

pub fn timeline(recording: &Recording) -> &Timeline {
    match recording.playback() {
        Playback::Ready(timeline) => timeline,
        other => panic!("{other:?}"),
    }
}

fn states(contents: &Contents) -> (Option<CompletionState>, Option<bool>, Option<bool>) {
    let published = contents.completion_state();
    (published, contents.capture_complete(), contents.valid())
}

#[test]
fn one_buffer_reads_different_cameras_and_recovers_after_a_failed_read() {
    let recording = Recording::open(&fixture("valid.h5")).unwrap();
    let mut buffer = cam_recorder_recording::ImageBuffer::default();
    for frame in [0, 4, 2] {
        assert_eq!(
            recording.read_image_into(1, frame, &mut buffer).unwrap(),
            &second_camera(frame as usize)
        );
        assert!(recording.read_image_into(0, 5, &mut buffer).is_err());
        assert_eq!(
            recording.read_image_into(0, frame, &mut buffer).unwrap(),
            &first_camera(frame as usize)
        );
    }
}

#[test]
fn every_image_of_a_valid_recording_is_at_its_position() {
    assert_is_valid(&Recording::open(&fixture("valid.h5")).unwrap());
}

/// In the older fixture the reported receipt is five nanoseconds later
/// than the timestamp of the image. Both clocks are readable there.
#[test]
fn older_receipt_times_do_not_confirm_the_log_or_spoil_the_recording() {
    let recording = Recording::open(&fixture("valid.h5")).unwrap();
    assert_is_valid(&recording);
    assert_eq!(recording.contents().last_received_ns(), None);
}

fn host_times(offset: i64) -> [i64; 5] {
    [0, 1, 2, 3, 4].map(|frame| 7_000_000_000 + frame * 10_000_000 + offset)
}

fn matching_receipts() -> Copy {
    Copy::of("valid.h5").edit(|root| {
        for (camera, offset) in [(CAMERA_1, 0), (CAMERA_3, 300)] {
            let observations = root.at(camera).at("observations");
            observations.column("received_timestamp_ns", &host_times(offset));
        }
    })
}

#[test]
fn the_last_receipt_can_be_from_either_camera() {
    let copy = matching_receipts();
    let recording = copy.open();
    assert_is_valid(&recording);
    assert_eq!(recording.contents().last_received_ns(), Some(7_040_000_300));

    // Separate timestamp columns must agree just like the shared ones.
    let copy = copy.edit(|root| {
        let camera = root.at(CAMERA_1);
        let observations = camera.at("observations");
        let times = host_times(600);
        camera.column("timestamp_ns", &times);
        observations.column("timestamp_ns", &times);
        observations.column("received_timestamp_ns", &times);
    });
    let recording = copy.open();
    assert_is_valid(&recording);
    assert_eq!(recording.contents().last_received_ns(), Some(7_040_000_600));
}

#[test]
fn the_last_receipt_requires_every_host_timestamp() {
    for problem in ["different", "missing", "other clock", "zero", "wrong image"] {
        let copy = matching_receipts().edit(|root| {
            let camera = root.at(CAMERA_1);
            let observations = camera.at("observations");
            let mut times = host_times(0);
            match problem {
                "different" => times[2] += 1,
                "missing" => times[2] = -1,
                "other clock" => observations.dictionary(
                    "clock_source",
                    &[0, 0, 1, 0, 0],
                    &["host-monotonic", "device"],
                ),
                "zero" => {
                    times[0] = 0;
                    camera.column("timestamp_ns", &times);
                    observations.column("timestamp_ns", &times);
                }
                "wrong image" => camera.column("timestamp_ns", &host_times(1)),
                _ => unreachable!(),
            }
            observations.column("received_timestamp_ns", &times);
        });
        let recording = copy.open();
        assert_eq!(recording.contents().last_received_ns(), None, "{problem}");
        if problem != "wrong image" {
            assert_is_valid(&recording);
        }
    }
}

/// The newest files have other headers, groups and indexes.
#[test]
fn files_in_the_latest_format_of_hdf5_read_the_same() {
    for name in ["valid-latest.h5", "valid-ordered.h5"] {
        assert_is_valid(&Recording::open(&fixture(name)).unwrap());
    }
}

fn assert_is_valid(recording: &Recording) {
    let contents = recording.contents();
    assert_eq!(recording.findings().iter().next(), None);
    let complete = Some(CompletionState::Complete);
    assert_eq!(states(contents), (complete, Some(true), Some(true)));
    assert!(recording.is_published());

    let [first, second] = &contents.cameras[..] else {
        panic!("{} cameras", contents.cameras.len());
    };
    assert_eq!((&*first.name, &*second.name), ("camera1", "camera3"));
    assert_eq!(second.hardware_id.as_deref(), Some("SYN-C"));
    assert_eq!(second.pixel_format(), Some(PixelFormat::Mono12));
    assert_eq!(second.orientation, Some(Orientation::Deg270));
    assert_eq!(
        second.frame_ids.as_deref(),
        Some(&[2000, 2001, 2002, 2003, 2004][..])
    );

    let timeline = timeline(recording);
    assert_eq!((timeline.len(), timeline.first_trigger_relative()), (5, -2));
    for position in 0..5 {
        let read = |camera| {
            let image = timeline.image(camera, position).unwrap();
            recording.read_image(camera, image).unwrap()
        };
        assert_eq!(read(0), first_camera(position as usize));
        assert_eq!(read(1), second_camera(position as usize));
    }
    assert_eq!(timeline.image(0, 5), None);
    assert_eq!(timeline.image(2, 0), None);
    assert!(recording.read_image(0, 5).is_err());
    assert!(recording.read_image(2, 0).is_err());
}

/// Without losses, a camera and its observations are links to the same columns.
/// Long recordings of many cameras would reach the memory limit if these were
/// read twice.
#[test]
fn columns_with_two_names_are_read_once() {
    const ROWS: u64 = 10_000;
    let bytes_read = |name: &str, is_linked: bool| {
        let copy = Copy::of("valid.h5").edit(|root| {
            let write = |group: &H5Group| {
                if name == "frame_id" {
                    group.column(name, &(0..ROWS).collect::<Vec<_>>());
                } else {
                    group.column(name, &(0..ROWS as i64).collect::<Vec<_>>());
                }
            };
            let camera = root.at(CAMERA_1);
            write(&camera.at("observations"));
            if is_linked {
                camera.delete_link(name).unwrap();
                let target = format!("/{CAMERA_1}/observations/{name}");
                camera.link(name, &target).unwrap();
            } else {
                write(&camera);
            }
        });
        copy.open().metadata_use().bytes_read
    };
    for name in ["timestamp_ns", "frame_id"] {
        let saved = bytes_read(name, false) - bytes_read(name, true);
        // Some bytes differ because the second column has a header.
        assert!(saved.abs_diff(8 * ROWS) < 2000, "{name}: {saved}");
    }
}

#[test]
fn a_lost_frame_leaves_a_hole_and_moves_no_other_image() {
    let recording = Recording::open(&fixture("dropped-frame.h5")).unwrap();
    let complete = Some(CompletionState::Complete);
    assert_eq!(
        states(recording.contents()),
        (complete, Some(true), Some(false))
    );
    assert_eq!(recording.findings().iter().next(), None);
    let timeline = timeline(&recording);
    let images = |camera| {
        (0..5)
            .map(|p| timeline.image(camera, p))
            .collect::<Vec<_>>()
    };
    assert_eq!(images(0), [0, 1, 2, 3, 4].map(Some));
    assert_eq!(images(1), [Some(0), Some(1), Some(2), None, Some(3)]);
    assert_eq!(recording.read_image(1, 3).unwrap(), second_camera(4));
}

#[test]
fn an_unfinished_recording_can_be_inspected_but_not_played() {
    let recording = Recording::open(&fixture("unfinished.incomplete.h5")).unwrap();
    let incomplete = Some(CompletionState::Incomplete);
    assert_eq!(
        states(recording.contents()),
        (incomplete, Some(false), Some(false))
    );
    assert_eq!(recording.findings().iter().next(), None);
    assert!(!recording.is_published());
    assert!(matches!(recording.playback(), Playback::Unpublished(_)));
    assert_eq!(recording.read_image(0, 2).unwrap(), first_camera(2));
}

#[test]
fn the_session_file_is_returned_byte_by_byte() {
    let recording = Recording::open(&fixture("valid.h5")).unwrap();
    assert_eq!(
        recording.effective_toml().unwrap(),
        "schema_version = 2\n# måling\n[camera1]\nhardware_id = \"SYN-A\"\n"
    );
}

#[test]
fn images_are_not_read_from_a_file_that_changed() {
    let copy = Copy::of("valid.h5");
    let recording = Recording::open(&copy.path).unwrap();
    assert!(recording.read_image(0, 0).is_ok());
    let mut bytes = std::fs::read(&copy.path).unwrap();
    bytes.push(0);
    std::fs::write(&copy.path, bytes).unwrap();
    assert!(recording.read_image(0, 0).is_err());
}

#[test]
fn observed_frames_say_when_each_image_arrived_and_which_one_was_lost() {
    let recording = Recording::open(&fixture("dropped-frame.h5")).unwrap();
    let frames = recording.observed_frames(1, "sdk-dma-transfer").unwrap();
    let images: Vec<_> = frames.iter().map(|frame| frame.image).collect();
    assert_eq!(images, [Some(0), Some(1), Some(2), None, Some(3)]);
    for (position, frame) in (0..).zip(&frames) {
        assert_eq!(frame.frame_id, Some(2000 + position));
        let arrival = 7_000_000_340 + position * 10_000_000;
        assert_eq!(frame.device_timestamp_ns, Some(arrival));
    }
    let frames = recording.observed_frames(1, "another-clock").unwrap();
    assert!(frames.iter().all(|f| f.device_timestamp_ns.is_none()));
    assert!(recording.observed_frames(2, "sdk-dma-transfer").is_err());
}

#[test]
fn device_timestamps_that_are_not_their_ticks_are_refused() {
    let copy = Copy::of("dropped-frame.h5").edit(|root| {
        let observations = root.at(CAMERA_3).at("observations");
        let ticks = (0..5).map(|row| 7_000_000_340 + row * 10_000_000 + u64::from(row == 3));
        observations.column("raw_ticks", &ticks.collect::<Vec<_>>());
    });
    let recording = copy.open();
    let error = recording
        .observed_frames(1, "sdk-dma-transfer")
        .unwrap_err();
    assert!(error.contains("contradict their own ticks"), "{error}");
    // They are not used then.
    assert!(recording.observed_frames(1, "another-clock").is_ok());
}

#[test]
fn a_recording_can_be_shared_between_threads() {
    let recording = Recording::open(&fixture("valid.h5")).unwrap();
    std::thread::scope(|scope| {
        for frame in 0..4 {
            let recording = &recording;
            scope.spawn(move || {
                let image = recording.read_image(1, frame).unwrap();
                assert_eq!(image, second_camera(frame as usize));
            });
        }
    });
}

/// The last step of the recorder is the final name.
#[test]
fn a_complete_file_with_the_name_of_an_unfinished_one_is_not_published() {
    let not_published = |copy: &Copy| {
        let recording = copy.open();
        assert_eq!(states(recording.contents()).2, Some(true));
        assert!(!recording.is_published());
        assert!(matches!(recording.playback(), Playback::Unpublished(_)));
        assert_eq!(recording.findings().errors().next(), None);
        let problem = &recording.findings().notes().next().unwrap().problem;
        assert!(problem.contains("was not published"), "{problem}");
    };
    not_published(&Copy::named("valid.h5", "clip.incomplete.h5"));
    not_published(&Copy::named("valid.h5", "clip.INCOMPLETE.2.h5"));
    #[cfg(unix)]
    {
        let mut copy = Copy::named("valid.h5", "clip.incomplete.h5");
        let link = copy.path.with_file_name("clip.h5");
        std::os::unix::fs::symlink(&copy.path, &link).unwrap();
        copy.path = link;
        not_published(&copy);
    }
}

#[test]
fn a_recording_that_failed_its_verification_does_not_play() {
    let copy = Copy::of("dropped-frame.h5").edit(|root| {
        root.at(RECORDING)
            .text("completion_state", "verification_failed");
    });
    let recording = copy.open();
    let failed = Some(CompletionState::VerificationFailed);
    assert_eq!(recording.contents().completion_state(), failed);
    assert!(!recording.is_published());
    assert!(matches!(recording.playback(), Playback::Unpublished(_)));
}

#[test]
fn a_change_that_keeps_the_size_is_noticed() {
    let copy = Copy::of("valid.h5");
    let recording = copy.open();
    let file = std::fs::File::options()
        .write(true)
        .open(&copy.path)
        .unwrap();
    file.set_modified(std::time::UNIX_EPOCH).unwrap();
    assert!(recording.read_image(0, 0).is_err());
}

/// The first and the third image have the same stored size.
#[cfg(unix)]
#[test]
fn a_change_is_noticed_even_if_the_time_of_the_file_was_set_back() {
    let copy = Copy::of("valid.h5");
    let recording = copy.open();
    let modified = std::fs::metadata(&copy.path).unwrap().modified().unwrap();
    let mut bytes = std::fs::read(&copy.path).unwrap();
    let [first, third] = [0, 2].map(|image| crate::images::first_camera_chunk(&bytes, image));
    assert_eq!(first.len(), third.len());
    bytes.copy_within(third, first.start);
    std::fs::write(&copy.path, bytes).unwrap();
    let file = std::fs::File::options().write(true).open(&copy.path);
    file.unwrap().set_modified(modified).unwrap();

    let changed = "the recording, its name or its permissions changed after it was opened, \
                   open it again";
    let error = recording.read_image(0, 0).unwrap_err();
    assert_eq!(error.to_string(), changed);
    assert_eq!(recording.effective_toml().unwrap_err(), changed);
}

/// Its checksum does not match any more, but that is not the reason.
#[test]
fn an_image_that_was_overwritten_is_called_changed() {
    let copy = Copy::of("valid.h5");
    let recording = copy.open();
    let comparison = copy.open();
    let bytes = std::fs::metadata(&copy.path).unwrap().len();
    std::fs::write(&copy.path, vec![0; bytes as usize + 1]).unwrap();
    let error = recording.read_image(0, 0).unwrap_err();
    let problem = "the recording changed after it was opened, open it again";
    assert_eq!(error.to_string(), problem);
    let mut buffer = cam_recorder_recording::ImageBuffer::default();
    let compared =
        comparison.matches_image(0, 0, (7, 5, PixelFormat::Mono8), &mut buffer, |_, _| {
            panic!("invalid image")
        });
    assert_eq!(compared.unwrap_err(), error);
}

/// This happens to whoever opens a recording at the moment of its publication.
#[cfg(unix)]
#[test]
fn a_new_name_counts_as_a_change_and_the_message_says_so() {
    let copy = Copy::named("valid.h5", "clip.incomplete.h5");
    let recording = copy.open();
    std::fs::rename(&copy.path, copy.path.with_file_name("clip.h5")).unwrap();
    let error = recording.read_image(0, 0).unwrap_err();
    let problem = "the recording, its name or its permissions changed after it was opened, \
                   open it again";
    assert_eq!(error.to_string(), problem);
}

/// Only its content can prove that it is the same recording.
#[cfg(unix)]
#[test]
fn an_open_recording_can_be_read_again_after_its_file_was_renamed_and_deleted() {
    let copy = Copy::of("valid.h5");
    let recording = copy.open();
    assert!(recording.is_untouched());
    let renamed = copy.path.with_file_name("renamed.h5");
    std::fs::rename(&copy.path, &renamed).unwrap();
    assert!(!recording.is_untouched());
    let again = recording.open_again().unwrap();
    assert!(again.is_untouched());
    let [before, now] = [&recording, &again].map(Recording::file_state);
    assert!(now.seems_renamed_from(&before) && !now.seems_renamed_from(&now));

    std::fs::remove_file(&renamed).unwrap();
    assert!(!again.is_untouched());
    let again = again.open_again().unwrap();
    assert_eq!(again.contents(), recording.contents());
    assert_eq!(again.read_image(0, 1).unwrap(), first_camera(1));
}
