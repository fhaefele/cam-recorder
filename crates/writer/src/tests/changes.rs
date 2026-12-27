//! What happens between writing a recording and giving it its final name.

use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering::Relaxed},
    },
};

use cam_recorder_events::Validity;
use cam_recorder_model::PixelFormat;
use cam_recorder_recording::{CompletionState, Playback, Recording};
use cam_recorder_segments::{NotCleared, SegmentOutcome};

use super::{
    contents::{ONE, THREE, assert_images, complete},
    rig::{Rig, Setup},
};
use crate::{
    Publication, Written,
    probe::{Probe, Production, Step},
    store::write_segment_with,
};

const INCOMPLETE: &str = "take-000001.incomplete.h5";

fn assert_send<T: Send>(_: &T) {}

#[track_caller]
fn failure(publication: Publication) -> String {
    match publication {
        Publication::Failed(failure) => failure.error,
        other => panic!("{other:?}"),
    }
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
        rig.fault(&reason, 0);
        let cleared = rig.selector.clear_for_publication(slot, written.outcome());
        let Err(NotCleared::Changed {
            slot: same,
            outcome,
        }) = cleared
        else {
            panic!("{cleared:?}");
        };
        slot = same;
        written = written.rewrite(outcome).unwrap();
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
