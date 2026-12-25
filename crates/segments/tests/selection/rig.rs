//! A selector with simulated cameras, a writer that never finishes by itself
//! and images that know whether they were released.

use cam_recorder_events::{
    Decision, ErrorType, EventId, Fault, FaultEvidence, HostNanos, RejectionReason, RequestSource,
    SegmentRef,
};
use cam_recorder_segments::*;
use std::{
    cell::RefCell,
    collections::BTreeSet,
    num::{NonZeroU32, NonZeroU64},
    rc::Rc,
};

/// The images that are not released yet, as (acquisition, camera, group).
#[derive(Clone, Default)]
pub struct Ledger(Rc<RefCell<BTreeSet<Key>>>);
type Key = (u64, usize, u64);

impl Ledger {
    pub fn lend(&self, key: Key) -> Image {
        assert!(self.0.borrow_mut().insert(key), "{key:?} was lent twice");
        Image {
            key,
            ledger: self.clone(),
        }
    }

    pub fn live(&self, camera: usize) -> usize {
        let images = self.0.borrow();
        images.iter().filter(|(_, c, _)| *c == camera).count()
    }

    pub fn is_empty(&self) -> bool {
        self.0.borrow().is_empty()
    }
}

/// Counts as released when it is dropped. It cannot be cloned.
pub struct Image {
    pub key: Key,
    ledger: Ledger,
}

impl Drop for Image {
    fn drop(&mut self) {
        let released = self.ledger.0.borrow_mut().remove(&self.key);
        assert!(released, "{:?} was released twice", self.key);
    }
}

impl std::fmt::Debug for Image {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self.key)
    }
}

pub fn windows(pre: u32, post: u32) -> Windows {
    Windows {
        pre_trigger_frames: pre,
        post_trigger_frames: NonZeroU32::new(post).unwrap(),
    }
}

pub fn camera_id(camera: usize) -> String {
    format!("cam-{}", ["red", "green", "blue", "grey"][camera])
}

pub fn accepted(frame_id: u64, received_ns: u64, image: Image) -> Frame<Image> {
    Frame {
        received_ns: HostNanos(received_ns),
        delivery: Delivery::Accepted { frame_id, image },
    }
}

pub fn lost(kind: LossKind, frame_id: Option<u64>, received_ns: u64) -> Frame<Image> {
    Frame {
        received_ns: HostNanos(received_ns),
        delivery: Delivery::Lost(LostFrame {
            kind,
            frame_id,
            error_code: None,
            error_description: None,
        }),
    }
}

/// A fault without facts that matter here. Different reasons are different
/// faults.
pub fn fault(reason: &str) -> Fault {
    Fault {
        reason: reason.into(),
        evidence: FaultEvidence::AcquisitionError {
            error_type: ErrorType::Acquisition,
        },
    }
}

pub struct Rig {
    pub selector: Selector<Image>,
    pub ledger: Ledger,
    pub cameras: usize,
    pub acquisition: u64,
    /// Added to the frame numbers of a camera, for gaps.
    pub skipped: Vec<u64>,
    /// The index of the next group.
    pub next_group: u64,
    clock: u64,
}

impl Rig {
    pub fn new(cameras: usize, pre: u32, post: u32, capacity: u64) -> Self {
        let ids = (0..cameras).map(camera_id).collect();
        let capacity = NonZeroU64::new(capacity).unwrap();
        Self {
            selector: Selector::new(ids, windows(pre, post), capacity),
            ledger: Ledger::default(),
            cameras,
            acquisition: 1,
            skipped: vec![0; cameras],
            next_group: 0,
            clock: 1000,
        }
    }

    pub fn now(&mut self) -> HostNanos {
        self.clock += 10;
        HostNanos(self.clock)
    }

    /// The next group. Frame numbers start at 1. Cameras are received one
    /// nanosecond after another.
    pub fn next(&mut self) -> Group<Image> {
        let index = self.next_group;
        self.next_group += 1;
        let received = self.now().0;
        let frame = |camera| {
            let image = self.ledger.lend((self.acquisition, camera, index));
            let frame_id = index + 1 + self.skipped[camera];
            accepted(frame_id, received + camera as u64, image)
        };
        Group {
            index,
            frames: (0..self.cameras).map(frame).collect(),
        }
    }

    pub fn observe(&mut self) -> Observed {
        let group = self.next();
        self.selector.observe(group).unwrap()
    }

    /// Observes groups whose pairing is known at once.
    pub fn groups(&mut self, count: usize) {
        for _ in 0..count {
            self.observe();
            self.selector.confirm_groups(self.next_group);
        }
    }

    pub fn key_press(&mut self) -> TriggerRequest {
        TriggerRequest {
            source: RequestSource::Keyboard,
            detected_ns: self.now(),
            configured_input: "Ctrl+R".into(),
            began_while_filling: false,
            route: None,
        }
    }

    pub fn commitment(&mut self) -> Commitment {
        let number = self.selector.next_recording_number();
        Commitment {
            boundary_group: self.selector.boundary().map_or(0, |b| b.group),
            segment: SegmentRef {
                event_id: EventId::new(format!("/data/clip-{number}.h5")).unwrap(),
                capture_acquisition_index: NonZeroU64::new(self.acquisition).unwrap(),
                configuration_revision: 0,
            },
            decided_ns: self.now(),
            committed_ns: self.now(),
        }
    }

    pub fn switch(&mut self, failure: Option<&str>) -> OutputSwitch {
        OutputSwitch {
            started_ns: self.now(),
            completed_ns: self.now(),
            failure: failure.map(Into::into),
        }
    }

    /// Switches the output to high if the request is accepted.
    pub fn commit(&mut self, ticket: Ticket) -> Decision {
        let commitment = self.commitment();
        let decision = self.selector.commit(ticket, commitment);
        if let Decision::Accepted { .. } = decision {
            let high = self.switch(None);
            self.selector.acknowledged_high(high).unwrap();
        }
        decision
    }

    pub fn decide(&mut self, request: TriggerRequest) -> Decision {
        let now = self.now();
        match self.selector.request(request, now) {
            Admission::Admitted(ticket) => self.commit(ticket),
            Admission::Refused(decision) => decision,
        }
    }

    pub fn low(&mut self) {
        let low = self.switch(None);
        self.selector.acknowledged_low(low).unwrap();
    }

    /// Accepts a request and finishes its acknowledgement.
    pub fn trigger(&mut self) {
        let request = self.key_press();
        assert_eq!(answer(&self.decide(request)), "accepted");
        self.low();
    }

    pub fn segment(&mut self) -> Segment<Image> {
        self.selector.hand_over().unwrap().segment
    }

    pub fn restart(&mut self, windows: Windows) -> Result<(), RestartRefused> {
        self.selector.restart(windows)?;
        self.acquisition += 1;
        self.next_group = 0;
        self.skipped.fill(0);
        Ok(())
    }
}

pub fn answer(decision: &Decision) -> &str {
    match decision {
        Decision::Accepted { .. } => "accepted",
        Decision::Rejected { reason, .. } => reason_word(reason),
    }
}

pub fn reason_word(reason: &RejectionReason) -> &str {
    reason.as_str()
}

pub fn frame_ids(segment: &Segment<Image>) -> Vec<Vec<u64>> {
    let ids = |camera: &CameraFrames<Image>| {
        let ids = camera.frames.iter().map(|frame| frame.frame_id().unwrap());
        ids.collect()
    };
    segment.cameras.iter().map(ids).collect()
}

pub fn loss_texts(segment: &Segment<Image>) -> Vec<String> {
    segment.outcome.losses().map(ToString::to_string).collect()
}
