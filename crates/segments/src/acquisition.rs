use crate::{
    Boundary, Frame, Group, InvalidGroup, Windows, fault::ReportedFault, pairing::Pairing,
};
use cam_recorder_events::HostNanos;
use std::collections::VecDeque;

/// The acquisition between a start and a stop of the pulses.
#[derive(Debug)]
pub(crate) struct Acquisition<H> {
    pub running: bool,
    pub next_group: u64,
    pub last_received: Vec<Option<HostNanos>>,
    /// The newest group, if it is complete.
    pub boundary: Option<Boundary>,
    /// The pre-trigger window. Its groups are complete and consecutive.
    pub history: VecDeque<Vec<Frame<H>>>,
    pub pairing: Pairing,
    pub faults: Vec<ReportedFault>,
}

impl<H> Acquisition<H> {
    pub fn new(cameras: usize) -> Self {
        Self {
            running: true,
            next_group: 0,
            last_received: vec![None; cameras],
            boundary: None,
            history: VecDeque::new(),
            pairing: Pairing::default(),
            faults: Vec::new(),
        }
    }

    pub fn check(&self, group: &Group<H>) -> Result<(), InvalidGroup> {
        if group.index != self.next_group {
            return Err(InvalidGroup::Index {
                expected: self.next_group,
                actual: group.index,
            });
        }
        if group.frames.len() != self.last_received.len() {
            return Err(InvalidGroup::CameraCount {
                expected: self.last_received.len(),
                actual: group.frames.len(),
            });
        }
        let mut times = group.frames.iter().zip(&self.last_received);
        match times.position(|(frame, last)| last.is_some_and(|last| frame.received_ns <= last)) {
            Some(camera) => Err(InvalidGroup::ReceiveTime { camera }),
            None => Ok(()),
        }
    }

    pub fn remember(&mut self, group: Group<H>, windows: Windows) {
        if self.boundary.is_none() {
            // A window across a damaged group would never be valid.
            self.history.clear();
            return;
        }
        self.history.push_back(group.frames);
        while self.history.len() > windows.pre_trigger_frames as usize {
            self.history.pop_front();
        }
    }

    pub fn is_ready(&self, windows: Windows) -> bool {
        self.running
            && self.boundary.is_some()
            && self.history.len() == windows.pre_trigger_frames as usize
    }
}
