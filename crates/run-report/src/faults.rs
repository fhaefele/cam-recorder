//! What the faults in a log mean for its recordings.
//!
//! A fault is only harmless for a recording if it is known that it happened
//! after the frames of that recording. Everything else raises doubt.

use crate::{
    clock::Position,
    counters,
    history::MAX_ID_BYTES,
    problems::{plural, shortened},
};
use cam_recorder_events::{
    EventBody, Fault, FaultEvidence, FrameLoss, IntegrityCounters, Record, SkippedFrameTriggers,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt,
    hash::{DefaultHasher, Hash, Hasher},
    num::NonZeroU64,
};

/// Distinct faults that are remembered to recognise a repeated one.
const MAX_KNOWN: usize = 4096;
const MAX_ACQUISITIONS: usize = 4096;
const MAX_CAMERAS: usize = 64;

/// How exactly the log tells when a fault happened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Place {
    /// At this line.
    Here,
    /// Some time before in the same acquisition. It must have had a line of its
    /// own then.
    Acquisition,
    /// Some time before in the session. It must have had a line of its own then.
    Session,
}

/// Why a single recording that is called valid can be wrong.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Doubt {
    /// It was judged after this fault of the same acquisition. All groups of
    /// frames can be shifted from then on.
    AfterFault(Position),
    /// A transport counter rose, and it was not read between the end of the
    /// recording and this line. The rise can be older than the recording.
    BeforeReading(Position),
    /// A transport counter rose while a recording was handed over that was judged
    /// before this one, or while this one was.
    HandedOver(Position),
}

impl fmt::Display for Doubt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AfterFault(at) => write!(
                f,
                "it was called valid after the fault in {at}, and the cameras were not started \
                 again between them"
            ),
            Self::BeforeReading(at) => write!(
                f,
                "{at} tells of a transport fault. It can be older than the end of this recording, \
                 because the transport counters were not read in between"
            ),
            Self::HandedOver(at) => write!(
                f,
                "{at} tells that a transport counter rose around the end of this recording or of \
                 an earlier one"
            ),
        }
    }
}

/// The faults of a session as far as they concern its recordings.
#[derive(Debug, Default)]
pub(crate) struct Faults {
    acquisitions: BTreeMap<NonZeroU64, Acquisition>,
    known: HashSet<u64>,
    /// Why no recording of the session is beyond doubt.
    everywhere: Option<String>,
    /// The cameras of faults that can be from any acquisition.
    blamed: BTreeSet<String>,
}

#[derive(Debug, Default)]
struct Acquisition {
    /// Why no recording of the acquisition is beyond doubt.
    everywhere: Option<String>,
    first: Option<Position>,
    /// The cameras that its faults name.
    blamed: BTreeSet<String>,
    /// How many Frame Triggers each camera skipped in known groups of frames.
    located: BTreeMap<String, u64>,
    /// The cameras that a count named, whether or not the skips are located.
    counted: BTreeSet<String>,
    /// The recordings that were judged before the first fault, in this order.
    judged: Vec<usize>,
    /// Where each of them is in `judged`.
    order: HashMap<usize, usize>,
    /// How many of them each counter of each camera covers with its last
    /// reading. What it counts later is about later frames, because the
    /// recorder reads the counters and judges the recordings one after the other.
    covered: BTreeMap<String, BTreeMap<&'static str, usize>>,
}

/// All faults that an event tells of.
pub(crate) fn in_event(body: &EventBody) -> Vec<(&Fault, Place)> {
    let of_episode = |fault| vec![(fault, Place::Session)];
    match body {
        EventBody::IntegrityFault(event) => vec![(&event.fault, Place::Here)],
        EventBody::RecoveryStarted(event) => vec![(&event.fault, Place::Acquisition)],
        EventBody::AcquisitionStopped(event) => {
            let faults = event.integrity_faults.iter();
            faults.map(|fault| (fault, Place::Acquisition)).collect()
        }
        EventBody::RecoveryRetry(event) => of_episode(&event.episode.fault),
        EventBody::RecoveryComplete(event) => of_episode(&event.episode.fault),
        EventBody::RecoveryCancelled(event) => of_episode(&event.episode.fault),
        EventBody::RecoveryFailed(event) => of_episode(&event.episode.fault),
        _ => Vec::new(),
    }
}

impl Faults {
    /// Why no recording of an acquisition is beyond doubt.
    pub(crate) fn doubt(&self, acquisition: NonZeroU64) -> Option<&str> {
        let of_acquisition = || self.acquisitions.get(&acquisition)?.everywhere.as_deref();
        self.everywhere.as_deref().or_else(of_acquisition)
    }

    /// The cameras that skipped Frame Triggers, in one acquisition or in all.
    pub(crate) fn skipping_cameras(&self, acquisition: Option<NonZeroU64>) -> BTreeSet<&str> {
        let is_meant = |index: NonZeroU64| acquisition.is_none_or(|wanted| wanted == index);
        let meant = self
            .acquisitions
            .iter()
            .filter(|(index, _)| is_meant(**index));
        let cameras = meant.flat_map(|(_, one)| one.counted.iter().chain(one.located.keys()));
        cameras.map(String::as_str).collect()
    }

    /// The cameras of the faults that can concern an acquisition.
    pub(crate) fn blamed_cameras(&self, acquisition: NonZeroU64) -> BTreeSet<&str> {
        let own = self.acquisitions.get(&acquisition).into_iter();
        let cameras = own.flat_map(|one| &one.blamed).chain(&self.blamed);
        cameras.map(String::as_str).collect()
    }

    /// Notes the cameras of a fault, so that somebody can look at them.
    pub(crate) fn blame(&mut self, record: &Record, place: Place, cameras: &[String]) {
        let blamed = if place == Place::Session {
            &mut self.blamed
        } else if let Some(acquisition) = self.acquisition(record.acquisition_index) {
            &mut acquisition.blamed
        } else {
            return;
        };
        for camera in cameras {
            if blamed.len() < MAX_CAMERAS && camera.len() <= MAX_ID_BYTES {
                blamed.insert(camera.clone());
            }
        }
    }

    /// Notes a line that cannot be read. It can tell of any fault.
    pub(crate) fn unreadable(&mut self, line: u64) {
        self.doubt_everything(format!(
            "line {line} of the log cannot be read and can tell of a fault"
        ));
    }

    /// Notes that a recording was judged. Its index comes back from
    /// [`observe`](Self::observe) if a later line raises doubt.
    pub(crate) fn judged(&mut self, recording: usize, acquisition: NonZeroU64) -> Option<Doubt> {
        let acquisition = self.acquisition(acquisition)?;
        if acquisition.first.is_none() {
            let place = acquisition.judged.len();
            acquisition.order.entry(recording).or_insert(place);
            acquisition.judged.push(recording);
        }
        acquisition.first.map(Doubt::AfterFault)
    }

    /// Notes which counters were read. The recorder tells of a fault that it
    /// finds in them before.
    pub(crate) fn read(&mut self, record: &Record, reading: &IntegrityCounters) {
        let Some(acquisition) = self.acquisition(record.acquisition_index) else {
            return;
        };
        let count = acquisition.judged.len();
        for (camera, counter) in counters::read(reading) {
            let is_known = acquisition.covered.contains_key(camera);
            // Without an entry more recordings are in doubt.
            if !is_known
                && (acquisition.covered.len() == MAX_CAMERAS || camera.len() > MAX_ID_BYTES)
            {
                continue;
            }
            let covered = acquisition.covered.entry(camera.into()).or_default();
            covered.insert(counter, count);
        }
    }

    /// Notes that counters of a camera rose. Returns the recordings that this
    /// can be about although they were judged before.
    pub(crate) fn rose<'a>(
        &mut self,
        at: Position,
        record: &Record,
        camera: &str,
        counters: impl IntoIterator<Item = &'a str>,
    ) -> Vec<(usize, Doubt)> {
        let Some(acquisition) = self.acquisition(record.acquisition_index) else {
            return Vec::new();
        };
        acquisition.first.get_or_insert(at);
        let covered = acquisition.covered.get(camera);
        let covered = |counter| covered.and_then(|all| all.get(counter)).copied();
        let from = counters.into_iter().map(covered).min().flatten();
        let from = from.unwrap_or(0).min(acquisition.judged.len());
        let affected = acquisition.judged.drain(from..);
        affected
            .map(|recording| (recording, Doubt::BeforeReading(at)))
            .collect()
    }

    /// Notes that a counter was another one after a recording was handed over than
    /// before. A reading can be older than the line about the hand-over and
    /// newer than the rise, so it does not spare this recording.
    pub(crate) fn rose_during_handover(
        &mut self,
        at: Position,
        record: &Record,
        (camera, counter): (&str, &str),
        recording: Option<(usize, NonZeroU64)>,
    ) -> Vec<(usize, Doubt)> {
        let affected = self.rose(at, record, camera, [counter]);
        let mut indices: Vec<_> = affected.into_iter().map(|(index, _)| index).collect();
        // The cameras can have been started again since the recording ended.
        if let Some((recording, captured_in)) = recording
            && let Some(acquisition) = self.acquisition(captured_in)
        {
            acquisition.first.get_or_insert(at);
            if let Some(&from) = acquisition.order.get(&recording) {
                let from = from.min(acquisition.judged.len());
                indices.extend(acquisition.judged.drain(from..));
            }
        }
        let doubted = indices.into_iter();
        doubted
            .map(|index| (index, Doubt::HandedOver(at)))
            .collect()
    }

    /// Notes a frame that did not arrive intact.
    pub(crate) fn lost_frame(&mut self, at: Position, record: &Record, body: &EventBody) {
        if matches!(body, EventBody::FrameLoss(FrameLoss::Observed(_)))
            && let Some(acquisition) = self.acquisition(record.acquisition_index)
        {
            acquisition.first.get_or_insert(at);
        }
    }

    /// Takes a fault. Returns whether it is new, and the recordings that it can
    /// be about although they were judged before.
    pub(crate) fn observe(
        &mut self,
        at: Position,
        record: &Record,
        fault: &Fault,
        place: Place,
    ) -> (bool, Vec<(usize, Doubt)>) {
        let index = record.acquisition_index;
        let is_new = self.is_new(index, fault, place);
        if !is_new {
            // The same facts again can only be the same fault.
            return (false, Vec::new());
        }
        let hidden = format!("{at} tells of a fault that has no line of its own");
        if place == Place::Session {
            self.doubt_everything(hidden);
            return (true, Vec::new());
        }
        let Some(acquisition) = self.acquisition(index) else {
            return (true, Vec::new());
        };
        acquisition.first.get_or_insert(at);
        if place == Place::Acquisition {
            acquisition.everywhere.get_or_insert(hidden);
        }
        match &fault.evidence {
            FaultEvidence::Transport(fault) => {
                let counters = fault.increments.keys().map(String::as_str);
                return (true, self.rose(at, record, &fault.camera_id, counters));
            }
            // They are found in the frames that they are about.
            FaultEvidence::FailedObservation(_)
            | FaultEvidence::DeliveryIdDiscontinuity(_)
            | FaultEvidence::AcquisitionError { .. }
            | FaultEvidence::InvalidObservation {}
            | FaultEvidence::MissingGroupMember { .. } => {}
            FaultEvidence::FrameTriggerCorrespondence(fault) => {
                acquisition.locate(late_cameras(
                    &fault.frame_intervals_ns,
                    fault.frame_period_ns,
                ));
            }
            FaultEvidence::SkippedFrameTriggers(counts) => {
                acquisition.count(at, index, counts);
            }
            FaultEvidence::Other { kind, .. } => {
                let doubt = format!(
                    "{at} tells of a fault that this version does not know: {}",
                    crate::problems::shortened(kind.clone())
                );
                acquisition.everywhere.get_or_insert(doubt);
            }
        }
        (true, Vec::new())
    }

    pub(crate) fn doubt_everything(&mut self, reason: String) {
        self.everywhere.get_or_insert(reason);
    }

    fn acquisition(&mut self, index: NonZeroU64) -> Option<&mut Acquisition> {
        if !self.acquisitions.contains_key(&index) && self.acquisitions.len() == MAX_ACQUISITIONS {
            self.doubt_everything("the log has more acquisitions than can be compared".into());
            return None;
        }
        Some(self.acquisitions.entry(index).or_default())
    }

    fn is_new(&mut self, acquisition: NonZeroU64, fault: &Fault, place: Place) -> bool {
        let hash = |acquisition: Option<NonZeroU64>| {
            let mut hasher = DefaultHasher::new();
            (acquisition, format!("{fault:?}")).hash(&mut hasher);
            hasher.finish()
        };
        let (here, anywhere) = (hash(Some(acquisition)), hash(None));
        let known = if place == Place::Session {
            anywhere
        } else {
            here
        };
        if self.known.contains(&known) {
            return false;
        }
        // There are two entries for each fault.
        if self.known.len() >= 2 * MAX_KNOWN {
            self.doubt_everything("the log has more faults than can be compared".into());
        } else {
            self.known.extend([here, anywhere]);
        }
        true
    }
}

impl Acquisition {
    fn locate(&mut self, skipped: Vec<(String, u64)>) {
        for (camera, more) in skipped {
            if self.located.len() == MAX_CAMERAS || camera.len() > MAX_ID_BYTES {
                let doubt = "the log has faults of more cameras than can be compared";
                self.everywhere.get_or_insert(doubt.into());
                return;
            }
            let located = self.located.entry(camera).or_default();
            *located = located.saturating_add(more);
        }
    }

    /// A count covers the time since the start of the acquisition. It only
    /// spares the recordings before it if every skip was located by then.
    fn count(&mut self, at: Position, index: NonZeroU64, counts: &SkippedFrameTriggers) {
        let camera = &counts.camera_id;
        if self.counted.len() < MAX_CAMERAS && camera.len() <= MAX_ID_BYTES {
            self.counted.insert(camera.clone());
        }
        let missing = counts
            .generated_frame_triggers
            .checked_sub(counts.delivered_frames);
        let located = self.located.get(camera).copied().unwrap_or_default();
        let doubt = match missing {
            // It contradicts the fault itself, which is no reason for trust.
            None | Some(0) => format!(
                "{at} says that camera {camera} skipped Frame Triggers in acquisition \
                 {index}, but its counts do not show it"
            ),
            Some(missing) if missing > located => format!(
                "camera {camera} skipped {} in acquisition {index}, as {at} counts, and \
                 nothing tells which recordings that affects",
                plural(missing, "Frame Trigger", "Frame Triggers")
            ),
            Some(_) => return,
        };
        self.everywhere.get_or_insert(shortened(doubt));
    }
}

/// The cameras that waited for more than one period, and for how many more.
pub(crate) fn late_cameras(
    intervals_ns: &BTreeMap<String, i64>,
    period_ns: u64,
) -> Vec<(String, u64)> {
    let Some(half) = NonZeroU64::new(period_ns.div_ceil(2)) else {
        return Vec::new();
    };
    intervals_ns
        .iter()
        .filter_map(|(camera, &interval)| {
            let halves = u64::try_from(interval).ok()? / half;
            let more = halves.div_ceil(2).saturating_sub(1);
            (halves >= 3).then(|| (camera.clone(), more.max(1)))
        })
        .collect()
}
