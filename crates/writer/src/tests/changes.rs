//! What happens between writing a recording and giving it its final name.

use std::{
    fs, io,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering::Relaxed},
    },
};

use cam_recorder_events::Validity;
use cam_recorder_model::PixelFormat;
use cam_recorder_recording::{CompletionState, Playback, Recording};
use cam_recorder_segments::{NotCleared, SegmentOutcome, Slot};

use super::{
    contents::{ONE, THREE, assert_images, complete},
    rig::{Rig, Setup},
};
use crate::{
    Publication, Written,
    probe::{Probe, Production, Step},
    store::write_segment_with,
    write::PAGE,
};

const INCOMPLETE: &str = "take-000001.incomplete.h5";

fn assert_send<T: Send>(_: &T) {}

#[track_caller]
fn failure(publication: Publication) -> String {
    match publication {
        Publication::Failed(failure, _) => failure.error,
        other => panic!("{other:?}"),
    }
}

#[test]
fn initial_timing_describes_both_checks_only_for_a_full_window() {
    let mut rig = Rig::new(Setup::small());
    rig.threads = NonZeroUsize::MIN;
    let (reservation, handoff) = rig.record();
    let (slot, written) = rig.write(reservation, handoff);
    let initial = written.initial_timing().unwrap();
    assert_eq!(initial.compression_helpers, 1);
    assert_eq!(initial.verify_incomplete_helpers, 1);
    assert_eq!(initial.verify_complete_helpers, 1);
    assert!(initial.compression_work_ns <= initial.image_stage_ns);
    assert!(initial.chunk_write_ns <= initial.image_stage_ns);
    let (slot, written) = rig.rewrite(slot, written, "a late fault");
    assert_eq!(written.initial_timing(), Some(initial));
    let (event, _) = complete(rig.publish(slot, Ok(written)));
    // No dispatch or worker clock for a direct call to the writer.
    assert!(event.timing.is_none());

    let mut rig = Rig::new(Setup::small());
    let (reservation, handoff) = rig.record_stopped(1, "stopped early");
    let (slot, written) = rig.write(reservation, handoff);
    assert!(written.initial_timing().is_none());
    assert!(matches!(
        rig.publish(slot, Ok(written)),
        Publication::Incomplete(_)
    ));
}

#[test]
fn what_is_found_out_while_the_file_is_written_gets_into_it() {
    let mut rig = Rig::new(Setup::small());
    let (reservation, handoff) = rig.record();
    let (slot, written) = rig.write(reservation, handoff);
    assert_send(&written);
    assert!(written.outcome().is_valid());
    for reason in ["the board lost its clock", "a second fault"] {
        rig.fault(reason, 0);
    }
    let (event, recording) = complete(rig.publish(slot, Ok(written)));
    let Validity::Invalid { cause } = &event.validity else {
        panic!("{event:?}");
    };
    assert!(cause.contains("the board lost its clock"), "{cause}");
    // There are no remains of the first outcome. Only which frame is affected is
    // not known.
    let findings: Vec<_> = recording.findings().iter().map(|f| &*f.problem).collect();
    let [unknown] = findings[..] else {
        panic!("{findings:?}");
    };
    assert!(unknown.starts_with("Frame positions are unknown"));
    let contents = recording.contents();
    assert_eq!(contents.valid(), Some(false));
    assert_eq!(contents.capture_complete(), Some(true));
    let losses = contents.losses.as_deref().unwrap();
    assert_eq!(losses.first(), Some(cause));
    assert!(losses[1].contains("a second fault"), "{losses:?}");
    for camera in [ONE, THREE] {
        assert_images(&recording, camera, &[0, 1, 2, 3, 4], PixelFormat::Mono8);
    }
    assert_eq!(rig.files(), ["take-000001.h5".to_owned()].into());
    assert_eq!(rig.retained(), 0);
}

/// The texts of the first change stand behind the images, and the second one
/// replaces them there.
#[test]
fn an_outcome_can_change_more_than_once() {
    let mut rig = Rig::new(Setup::small());
    let (reservation, handoff) = rig.record();
    let (mut slot, mut written) = rig.write(reservation, handoff);
    let length = |rig: &Rig| rig.path(INCOMPLETE).metadata().unwrap().len();
    let first_length = length(&rig);
    for reason in ["first ".repeat(500), "second ".repeat(500)] {
        (slot, written) = rig.rewrite(slot, written, &reason);
        assert!(length(&rig) > first_length + 3000);
    }
    let (_, recording) = complete(rig.publish(slot, Ok(written)));
    let losses = recording.contents().losses.as_deref().unwrap();
    assert!(losses.iter().any(|loss| loss.contains("first first")));
    assert!(losses.iter().any(|loss| loss.contains("second second")));
    for camera in [ONE, THREE] {
        assert_images(&recording, camera, &[0, 1, 2, 3, 4], PixelFormat::Mono8);
    }
}

/// Keeps the file as it is on the disk at every step after its first check.
struct States {
    path: PathBuf,
    files: Mutex<Vec<(Step, Vec<u8>)>>,
}

impl States {
    fn of(rig: &Rig) -> Arc<Self> {
        Arc::new(Self {
            path: rig.path(INCOMPLETE),
            files: Mutex::default(),
        })
    }

    /// Each change wrote into one page of what was in use, apart from the end of
    /// the file.
    #[track_caller]
    fn assert_changes(&self, changes: usize) {
        let files = self.files.lock().unwrap();
        let is_whole = |(step, _): &&(Step, _)| *step != Step::Overwriting;
        let whole: Vec<_> = files.iter().filter(is_whole).collect();
        let changed = whole.windows(2).filter_map(|files| match files {
            [(Step::RoomMade, before), (_, after)] => Some(changed_pages(before, after)),
            _ => None,
        });
        assert_eq!(changed.collect::<Vec<_>>(), vec![1; changes]);
    }
}

impl Probe for States {
    fn reached(&self, step: Step) -> io::Result<()> {
        if step >= Step::Verified {
            let file = fs::read(&self.path)?;
            self.files.lock().unwrap().push((step, file));
        }
        Ok(())
    }
}

fn end_of(file: &[u8]) -> usize {
    u64::from_le_bytes(file[40..48].try_into().unwrap()) as usize
}

/// The pages that both files use and that are different. The end of the file
/// does not count, because it is written before.
fn changed_pages(before: &[u8], after: &[u8]) -> usize {
    let shared = end_of(before).min(end_of(after));
    let page = PAGE as usize;
    let page_differs = |start: &usize| {
        let bytes = *start..shared.min(start + page);
        let mut before = before[bytes.clone()].to_vec();
        if *start == 0 {
            before[40..48].copy_from_slice(&after[40..48]);
        }
        before != after[bytes]
    };
    (0..shared).step_by(page).filter(page_differs).count()
}

/// Whatever a kill or a power failure leaves of a compared recording has all of
/// its images and says what was known about it at some time.
#[test]
fn every_state_of_a_changed_recording_is_readable_and_true() {
    let [long, other_long] = ["x", "y"].map(|text| text.repeat(20_000));
    for (lost, stopped, reasons) in [
        (0, None, ["first", "second", "third"]),
        (1000, None, ["first", "second", "third"]),
        (1000, None, [&*long, "second", &*other_long]),
        (30, Some("z".repeat(2000)), ["first", &*long, "third"]),
    ] {
        let mut rig = Rig::new(Setup::long(if lost == 0 { 1000 } else { lost + 10 }));
        let (reservation, handoff) = match (lost, &stopped) {
            (0, _) => rig.record(),
            (_, None) => rig.record_losses(),
            (_, Some(reason)) => rig.record_stopped(lost, reason),
        };
        let images = |camera: usize| {
            let cameras = handoff.segment.cameras()[camera].frames.iter();
            let groups = (0..).zip(cameras);
            let groups = groups.filter_map(|(group, frame)| frame.as_ref().ok().map(|_| group));
            groups.collect::<Vec<u64>>()
        };
        let images = [(ONE, images(0)), (THREE, images(1))];
        let path = rig.path(INCOMPLETE);
        // Whether it is a state that the recording was meant to have.
        let look = |path: &Path| {
            let recording = Recording::open(path).unwrap();
            for (camera, groups) in &images {
                assert_images(&recording, *camera, groups, PixelFormat::Mono8);
            }
            let contents = recording.contents();
            assert!(contents.completion_state().is_some());
            assert!(matches!(recording.playback(), Playback::Unpublished(_)));
            let findings = recording.findings().iter().map(|finding| &finding.problem);
            let findings = findings.filter(|text| {
                // Both are true.
                !text.starts_with("Frame positions are unknown")
                    && !text.contains("it was not published")
            });
            assert_eq!(findings.collect::<Vec<_>>(), Vec::<&String>::new());
            let recording = &contents.recording;
            format!(
                "{recording:?} {:?} {:?}",
                contents.losses, contents.evidence
            )
            .replace("\"complete\"", "\"incomplete\"")
        };

        let states = States::of(&rig);
        let session = Arc::clone(&rig.session);
        let mut slot = handoff.slot;
        let (segment, outcome) = (handoff.segment, handoff.provisional_outcome);
        let probe = Arc::clone(&states) as Arc<dyn Probe>;
        let threads = rig.threads;
        let written = write_segment_with(reservation, segment, outcome, session, threads, probe);
        let mut written = written.unwrap();
        let mut outcomes = vec![look(&path)];
        for reason in reasons {
            (slot, written) = rig.rewrite(slot, written, reason);
            outcomes.push(look(&path));
        }

        let scratch = tempfile::tempdir().unwrap();
        let partial = scratch.path().join("partial.incomplete.h5");
        // Every outcome is written, and marked as complete if it is.
        states.assert_changes(if stopped.is_some() { 3 } else { 7 });
        let files = std::mem::take(&mut *states.files.lock().unwrap());
        let mut files: Vec<_> = files.into_iter().map(|(_, file)| file).collect();
        files.dedup();
        let mut outcome = 0;
        for (index, file) in files.iter().enumerate() {
            fs::write(&partial, file).unwrap();
            let seen = look(&partial);
            let of_file = outcomes.iter().position(|known| *known == seen);
            let of_file = of_file.expect("the file says something that was never true");
            assert!(of_file == outcome || of_file == outcome + 1);
            outcome = of_file;
            let Some(next) = files.get(index + 1) else {
                continue;
            };
            // What is written behind the end may be there only in part.
            let end = end_of(file);
            if file[end..] == next[end..] {
                continue;
            }
            for missing in 0..2 {
                let mut torn = next.clone();
                torn[..end].copy_from_slice(&file[..end]);
                let pages = torn[end..].chunks_mut(PAGE as usize);
                pages.skip(missing).step_by(2).for_each(|page| page.fill(0));
                fs::write(&partial, torn).unwrap();
                assert_eq!(look(&partial), seen);
            }
        }
        assert_eq!(outcome, reasons.len());

        assert_marked_with_one_page(&mut rig, slot, written);
    }
}

/// The mark of a recording that is not published after all.
#[track_caller]
fn assert_marked_with_one_page(rig: &mut Rig, slot: Slot, written: Written) {
    let path = rig.path(INCOMPLETE);
    let before = fs::read(&path).unwrap();
    rig.fault("too late", 0);
    let cleared = rig.selector.clear_for_publication(slot, written.outcome());
    let Err(NotCleared::Changed { slot, outcome }) = cleared else {
        panic!("{cleared:?}");
    };
    let clearance = rig.selector.clear_for_publication(slot, &outcome).unwrap();
    failure(written.publish(&clearance).finish());
    assert_failed(rig, INCOMPLETE);
    assert_eq!(changed_pages(&before, &fs::read(&path).unwrap()), 1);
}

/// The mark moves the reason within the file.
#[test]
fn a_recording_that_ended_early_can_be_marked_whatever_the_reason() {
    let lengths = (1..=501).step_by(20).chain([500, 690, 2000, 100_000]);
    for (length, is_changed) in lengths.flat_map(|length| [(length, false), (length, true)]) {
        let mut rig = Rig::new(Setup::long(10));
        let (reservation, handoff) = rig.record_stopped(5, &"z".repeat(length));
        let (mut slot, mut written) = rig.write(reservation, handoff);
        if is_changed {
            (slot, written) = rig.rewrite(slot, written, "first");
        }
        assert_marked_with_one_page(&mut rig, slot, written);
    }
}

/// What a mark changes must not lie on both sides of the border of two pages.
#[test]
fn a_change_needs_one_page_wherever_the_file_ends() {
    for images in (1..=61).step_by(5) {
        let mut rig = Rig::new(Setup::long(images));
        let (reservation, handoff) = rig.record();
        let states = States::of(&rig);
        let written = write_segment_with(
            reservation,
            handoff.segment,
            handoff.provisional_outcome,
            Arc::clone(&rig.session),
            NonZeroUsize::MIN,
            Arc::clone(&states) as Arc<dyn Probe>,
        );
        let (mut slot, mut written) = (handoff.slot, written.unwrap());
        for reason in ["first", "second"] {
            (slot, written) = rig.rewrite(slot, written, reason);
        }
        complete(rig.publish(slot, Ok(written)));
        states.assert_changes(5);
    }
}

/// Fails when `step` is reached for the second time.
struct SecondTime(Step, AtomicU32);

impl Probe for SecondTime {
    fn reached(&self, step: Step) -> io::Result<()> {
        if step == self.0 && self.1.fetch_add(1, Relaxed) == 1 {
            return Err(io::ErrorKind::StorageFull.into());
        }
        Ok(())
    }
}

#[test]
fn a_recording_whose_outcome_cannot_be_replaced_is_not_published() {
    for step in [
        Step::Verified,
        Step::RoomMade,
        Step::MarkedComplete,
        Step::ReadyToSync,
    ] {
        let mut rig = Rig::new(Setup::small());
        let (reservation, handoff) = rig.record();
        let written = write_segment_with(
            reservation,
            handoff.segment,
            handoff.provisional_outcome,
            Arc::clone(&rig.session),
            rig.threads,
            Arc::new(SecondTime(step, AtomicU32::new(0))),
        );
        rig.fault("the board lost its clock", 0);
        let error = failure(rig.publish(handoff.slot, written));
        assert!(error.contains("no storage space"), "{error}");
        assert!(error.contains(INCOMPLETE), "{error}");
        assert_failed(&rig, INCOMPLETE);
        assert_eq!(rig.retained(), 0);
    }
}

/// The recording only has its temporary name and says that it is not good.
fn assert_failed(rig: &Rig, name: &str) {
    let kept = Recording::open(&rig.path(name)).unwrap();
    let state = kept.contents().completion_state();
    assert_eq!(state, Some(CompletionState::VerificationFailed));
    assert!(matches!(kept.playback(), Playback::Unpublished(_)));
    assert!(!rig.path(&name.replace(".incomplete", "")).exists());
}

/// Otherwise the images of one recording would get the name of another one.
#[test]
fn a_reservation_counts_only_for_its_recording() {
    let mut rig = Rig::new(Setup::small());
    let (first, first_handoff) = rig.record();
    let (second, second_handoff) = rig.record();
    for (reservation, handoff) in [(second, first_handoff), (first, second_handoff)] {
        let publication = rig.store_handoff(reservation, handoff, Arc::new(Production));
        let error = failure(publication);
        assert!(error.contains("reserved for another recording"), "{error}");
    }
    assert_eq!(rig.files(), [].into());
    assert_eq!(rig.retained(), 0);
    let next = rig.store_with(Arc::new(Production));
    assert!(matches!(next, Publication::Complete(_)), "{next:?}");
}

/// Mixing up two recordings must not publish the wrong one.
#[test]
fn a_clearance_counts_only_for_its_recording() {
    let mut rig = Rig::new(Setup::small());
    let (reservation, handoff) = rig.record();
    let (first, first_written) = rig.write(reservation, handoff);
    let (reservation, handoff) = rig.record();
    let (_second, second_written) = rig.write(reservation, handoff);
    let clearance = rig
        .selector
        .clear_for_publication(first, first_written.outcome());
    let clearance = clearance.unwrap();
    let error = failure(second_written.publish(&clearance).finish());
    assert!(error.contains("was for something else"), "{error}");
    assert_failed(&rig, "take-000002.incomplete.h5");
    complete(first_written.publish(&clearance).finish());
}

/// Every session counts its recordings from 1.
#[test]
fn a_clearance_counts_only_for_its_session() {
    let [mut one, mut other] = [(), ()].map(|()| Rig::new(Setup::small()));
    let (reservation, handoff) = one.record();
    let (slot, written) = one.write(reservation, handoff);
    let (reservation, handoff) = other.record();
    let (_other_slot, other_written) = other.write(reservation, handoff);
    // Only the other session knows that its recording is not valid.
    other.fault("the board lost its clock", 0);
    let cleared = one.selector.clear_for_publication(slot, written.outcome());
    let clearance = cleared.unwrap();
    assert_eq!(clearance.outcome(), other_written.outcome());
    let error = failure(other_written.publish(&clearance).finish());
    assert!(error.contains("was for something else"), "{error}");
    assert_failed(&other, INCOMPLETE);
    complete(written.publish(&clearance).finish());
}

#[test]
fn a_clearance_counts_only_for_its_outcome() {
    let mut rig = Rig::new(Setup::small());
    let (reservation, handoff) = rig.record();
    let (slot, written) = rig.write(reservation, handoff);
    rig.fault("the board lost its clock", 0);
    let cleared = rig.selector.clear_for_publication(slot, written.outcome());
    let Err(NotCleared::Changed { slot, outcome }) = cleared else {
        panic!("{cleared:?}");
    };
    let clearance = rig.selector.clear_for_publication(slot, &outcome).unwrap();
    failure(written.publish(&clearance).finish());
    assert_failed(&rig, INCOMPLETE);
}

#[test]
fn a_failure_after_linking_preserves_the_publication_state() {
    let mut rig = Rig::new(Setup::small());
    let (reservation, handoff) = rig.record();
    let (slot, written) = rig.write(reservation, handoff);
    let clearance = rig
        .selector
        .clear_for_publication(slot, written.outcome())
        .unwrap();
    let published = written.publish(&clearance);
    // Replacing the temporary name makes its removal fail after the link succeeded.
    fs::rename(rig.path(INCOMPLETE), rig.path("moved")).unwrap();
    fs::write(rig.path(INCOMPLETE), b"another file").unwrap();
    assert!(matches!(
        published.finish(),
        Publication::Failed(_, cam_recorder_output::Published::Yes)
    ));
    assert!(rig.path("take-000001.h5").exists());
    assert_eq!(fs::read(rig.path(INCOMPLETE)).unwrap(), b"another file");
}

/// The slot is free although the disk has not confirmed the name yet.
#[test]
fn images_are_released_before_anybody_waits_for_the_disk() {
    let mut rig = Rig::new(Setup::small());
    let (reservation, handoff) = rig.record();
    let (slot, written) = rig.write(reservation, handoff);
    assert_eq!(rig.retained(), 5);
    let cleared = rig.selector.clear_for_publication(slot, written.outcome());
    let clearance = cleared.unwrap();
    let published = written.publish(&clearance);
    assert_eq!(rig.retained(), 0);
    assert!(rig.path("take-000001.h5").exists());
    rig.selector.release(clearance).unwrap();
    assert_send(&published);
    complete(published.finish());
}

#[test]
fn a_recording_that_is_given_up_keeps_its_temporary_name() {
    let mut rig = Rig::new(Setup::small());
    let (reservation, handoff) = rig.record();
    let (slot, written): (_, Written) = rig.write(reservation, handoff);
    assert_eq!(*written.outcome(), SegmentOutcome::Valid);
    drop(written);
    rig.selector.abandon(slot).unwrap();
    assert_eq!(rig.files(), [INCOMPLETE.to_owned()].into());
    let kept = Recording::open(&rig.path(INCOMPLETE)).unwrap();
    assert!(matches!(kept.playback(), Playback::Unpublished(_)));
}
