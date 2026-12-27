//! What the faults in a log mean for its recordings.
//!
//! A fault is only harmless for a recording if it is known that it happened
//! after the frames of that recording. Everything else raises doubt.

use crate::{
    clock::Position,
    counters::{self, Counter, Levels, Unexplained},
    history::MAX_ID_BYTES,
    problems::{plural, shortened},
};
use cam_recorder_events::{
    CorrespondenceFault, DeviceNanos, EventBody, Fault, FaultEvidence, FrameLoss, HostNanos,
    IntegrityCounters, Record, SkippedFrameTriggers, TransportCounters,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, hash_map::Entry},
    fmt,
    hash::{DefaultHasher, Hash, Hasher},
    num::NonZeroU64,
};

/// Distinct faults that are remembered to recognise a repeated one.
const MAX_KNOWN: usize = 4096;
const MAX_ACQUISITIONS: usize = 4096;
const MAX_CAMERAS: usize = 64;

/// The number of a camera in [`Faults::cameras`].
pub(crate) type Camera = usize;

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
    /// It was judged after a counter rose without a fault that tells of it, in the
    /// same acquisition.
    AfterRise(Position),
    /// A transport counter rose, and it was not read between the end of the
    /// recording and this line. The rise can be older than the recording.
    BeforeReading(Position),
    /// A transport counter rose while a recording was handed over that was judged
    /// before this one, or while this one was.
    HandedOver(Position),
    /// No line tells when a counter rose.
    Untold(Position),
    /// A fault was written after the recording was judged, but has an earlier time.
    /// Two threads can do that, so it need not be wrong.
    Earlier(Position),
}

impl fmt::Display for Doubt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AfterRise(at) => write!(
                f,
                "it was called valid after a transport counter rose ({at}), and the cameras were \
                 not started again between them"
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
            Self::Untold(at) => write!(
                f,
                "{at} has a value of a transport counter that no line before it explains"
            ),
            Self::Earlier(at) => write!(
                f,
                "{at} tells of a fault, and its time is before the end of this recording"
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
    /// The names of all cameras. There are at most [`MAX_CAMERAS`], and
    /// everything else only has their numbers.
    cameras: Vec<String>,
    /// The cameras of faults that can be from any acquisition.
    blamed: BTreeSet<Camera>,
}

#[derive(Debug, Default)]
struct Acquisition {
    /// Why no recording of the acquisition is beyond doubt.
    everywhere: Option<String>,
    /// Where a counter rose for the first time. No request is accepted after a
    /// fault, so only recordings before a fault can be valid, but the line of
    /// this one can be missing.
    first: Option<Position>,
    /// The cameras that its faults name.
    blamed: BTreeSet<Camera>,
    /// The groups of frames in which each camera skipped Frame Triggers.
    located: BTreeMap<Camera, Located>,
    /// The cameras that a count named, whether or not the skips are located.
    counted: BTreeSet<Camera>,
    /// The recordings that were judged before the first rise, in this order. Each
    /// with the latest time up to it, because two threads can write lines in
    /// another order than their times.
    judged: Vec<(usize, HostNanos)>,
    /// Where each of them is in `judged`.
    order: HashMap<usize, usize>,
    /// How many of them each counter of each camera covers with its last
    /// reading. What it counts later is about later frames, because the
    /// recorder reads the counters and judges the recordings one after the other.
    covered: BTreeMap<(Camera, Counter), usize>,
    levels: Levels,
    /// A line tells of a frame that did not arrive intact.
    has_loss: bool,
}

/// Where a camera skipped Frame Triggers, up to a line of the log.
#[derive(Clone, Copy, Debug, Default)]
struct Located {
    skipped: u64,
    /// The number and the time of the last such frame.
    last: Option<(Option<u64>, Option<DeviceNanos>)>,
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
        self.names(cameras)
    }

    /// The cameras of the faults that can concern an acquisition.
    pub(crate) fn blamed_cameras(&self, acquisition: NonZeroU64) -> BTreeSet<&str> {
        let own = self.acquisitions.get(&acquisition).into_iter();
        self.names(own.flat_map(|one| &one.blamed).chain(&self.blamed))
    }

    fn names<'a>(&self, cameras: impl Iterator<Item = &'a Camera>) -> BTreeSet<&str> {
        cameras.map(|&camera| &*self.cameras[camera]).collect()
    }

    /// The number of a camera, or nothing if there is no room for its name.
    fn camera(&mut self, name: &str) -> Option<Camera> {
        let known = self.cameras.iter().position(|camera| camera == name);
        if known.is_none() {
            if self.cameras.len() == MAX_CAMERAS || name.len() > MAX_ID_BYTES {
                self.doubt_everything("the log has more cameras than can be compared".into());
                return None;
            }
            self.cameras.push(name.to_owned());
        }
        known.or(Some(self.cameras.len() - 1))
    }

    /// Notes the cameras of a fault, so that somebody can look at them.
    pub(crate) fn blame(&mut self, record: &Record, place: Place, cameras: &[String]) {
        let cameras: Vec<_> = cameras.iter().filter_map(|one| self.camera(one)).collect();
        if place == Place::Session {
            self.blamed.extend(cameras);
        } else if let Some(acquisition) = self.acquisition(record.acquisition_index) {
            acquisition.blamed.extend(cameras);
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
    pub(crate) fn judged(
        &mut self,
        recording: usize,
        acquisition: NonZeroU64,
        time: HostNanos,
    ) -> Option<Doubt> {
        let acquisition = self.acquisition(acquisition)?;
        if acquisition.first.is_none()
            && let Entry::Vacant(place) = acquisition.order.entry(recording)
        {
            place.insert(acquisition.judged.len());
            let before = acquisition.judged.last();
            let latest = before.map_or(time, |(_, before)| time.max(*before));
            acquisition.judged.push((recording, latest));
        }
        acquisition.first.map(Doubt::AfterRise)
    }

    /// Notes which counters were read. The recorder tells of a fault that it
    /// finds in them before.
    pub(crate) fn read(&mut self, record: &Record, reading: &IntegrityCounters) {
        let counters = counters::read(reading);
        let read: Vec<_> = counters
            .filter_map(|(camera, counter)| Some((self.camera(camera)?, counter)))
            .collect();
        if let Some(acquisition) = self.acquisition(record.acquisition_index) {
            let count = acquisition.judged_by(record.monotonic_ns);
            for counter in read {
                let covered = acquisition.covered.entry(counter).or_default();
                *covered = count.max(*covered);
            }
        }
    }

    /// Notes the time of a fault or a lost frame. Returns the recordings that were
    /// judged later although their lines come first.
    pub(crate) fn happened(&mut self, at: Position, record: &Record) -> Vec<(usize, Doubt)> {
        let Some(acquisition) = self.acquisition(record.acquisition_index) else {
            return Vec::new();
        };
        let from = acquisition.judged_by(record.monotonic_ns);
        acquisition.take_judged(from, Doubt::Earlier(at))
    }

    /// Notes that the counters can begin again. The frame numbers of a fault need
    /// no such note, because the recorder does not start the cameras again after
    /// a fault without a new acquisition.
    pub(crate) fn restarted(&mut self, acquisition: NonZeroU64) {
        if let Some(acquisition) = self.acquisitions.get_mut(&acquisition) {
            acquisition.levels = Levels::default();
        }
    }

    /// Takes the values of the counters of a camera in an acquisition. Returns
    /// those that no line explains.
    pub(crate) fn compare(
        &mut self,
        acquisition: NonZeroU64,
        camera: &str,
        values: &TransportCounters,
    ) -> Vec<Unexplained> {
        let Some(camera) = self.camera(camera) else {
            return Vec::new();
        };
        let acquisition = self.acquisition(acquisition);
        acquisition.map_or_else(Vec::new, |one| one.levels.take(camera, values))
    }

    /// Whether some line tells of the frames that an acquisition lost.
    pub(crate) fn has_loss(&mut self, acquisition: NonZeroU64) -> bool {
        let acquisition = self.acquisition(acquisition);
        acquisition.is_none_or(|acquisition| acquisition.has_loss)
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
        let camera = self.camera(camera);
        let Some(acquisition) = self.acquisition(record.acquisition_index) else {
            return Vec::new();
        };
        acquisition.first.get_or_insert(at);
        let covered = |counter| {
            let counter = (camera?, Counter::named(counter)?);
            acquisition.covered.get(&counter).copied()
        };
        let from = counters.into_iter().map(covered).min().flatten();
        acquisition.take_judged(from.unwrap_or(0), Doubt::BeforeReading(at))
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
        let mut affected = self.rose(at, record, camera, [counter]);
        // The cameras can have been started again since the recording ended.
        if let Some((recording, captured_in)) = recording
            && let Some(acquisition) = self.acquisition(captured_in)
        {
            acquisition.first.get_or_insert(at);
            if let Some(&from) = acquisition.order.get(&recording) {
                affected.extend(acquisition.take_judged(from, Doubt::HandedOver(at)));
            }
        }
        let affected = affected.into_iter();
        affected
            .map(|(index, _)| (index, Doubt::HandedOver(at)))
            .collect()
    }

    /// Notes that a counter has another value than the lines before it explain. The
    /// line about its fault is missing and can have been before any reading, so
    /// no reading spares a recording.
    pub(crate) fn rose_untold(
        &mut self,
        at: Position,
        acquisition: NonZeroU64,
    ) -> Vec<(usize, Doubt)> {
        let Some(acquisition) = self.acquisition(acquisition) else {
            return Vec::new();
        };
        acquisition.first.get_or_insert(at);
        acquisition.take_judged(0, Doubt::Untold(at))
    }

    /// Notes a frame that did not arrive intact.
    pub(crate) fn lost_frame(&mut self, record: &Record, body: &EventBody) {
        if matches!(body, EventBody::FrameLoss(FrameLoss::Observed(_)))
            && let Some(acquisition) = self.acquisition(record.acquisition_index)
        {
            acquisition.has_loss = true;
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
        if place == Place::Acquisition {
            acquisition.everywhere.get_or_insert(hidden);
        }
        match &fault.evidence {
            FaultEvidence::Transport(fault) => {
                self.explain(index, &fault.camera_id, &fault.after);
                let counters = fault.increments.keys().map(String::as_str);
                return (true, self.rose(at, record, &fault.camera_id, counters));
            }
            // They are found in the frames that they are about.
            FaultEvidence::FailedObservation(_)
            | FaultEvidence::DeliveryIdDiscontinuity(_)
            | FaultEvidence::AcquisitionError { .. }
            | FaultEvidence::InvalidObservation {}
            | FaultEvidence::MissingGroupMember { .. } => acquisition.has_loss = true,
            FaultEvidence::FrameTriggerCorrespondence(fault) => self.locate(at, index, fault),
            FaultEvidence::SkippedFrameTriggers(counts) => self.count(at, index, counts),
            FaultEvidence::Other { kind, .. } => {
                let doubt = format!(
                    "{at} tells of a fault that this version does not know: {}",
                    shortened(kind.clone())
                );
                acquisition.everywhere.get_or_insert(doubt);
            }
        }
        (true, Vec::new())
    }

    /// Takes the values of a line that also tells of their change.
    pub(crate) fn explain(
        &mut self,
        acquisition: NonZeroU64,
        camera: &str,
        values: &TransportCounters,
    ) {
        if let Some(camera) = self.camera(camera)
            && let Some(acquisition) = self.acquisition(acquisition)
        {
            acquisition.levels.explain(camera, values);
        }
    }

    /// Notes the group of frames in which cameras skipped Frame Triggers. The
    /// recorder finds one after the other. An older one again would be counted
    /// twice.
    fn locate(&mut self, at: Position, index: NonZeroU64, fault: &CorrespondenceFault) {
        for (name, more) in late_cameras(&fault.frame_intervals_ns, fault.frame_period_ns) {
            let Some(camera) = self.camera(&name) else {
                return;
            };
            let frame_id = fault.frame_ids.get(&name).copied().flatten();
            let timestamp = fault.frame_timestamps_ns.get(&name).copied();
            let Some(acquisition) = self.acquisition(index) else {
                return;
            };
            let located = acquisition.located.entry(camera).or_default();
            let is_newer = located.last.is_none_or(|(last_id, last_timestamp)| {
                is_above(frame_id, last_id) && is_above(timestamp, last_timestamp)
            });
            if is_newer {
                located.skipped = located.skipped.saturating_add(more);
                located.last = Some((frame_id, timestamp));
            } else {
                let doubt = format!(
                    "{at} tells of a frame of camera {name} that is not newer than the one of an \
                     earlier fault"
                );
                acquisition.everywhere.get_or_insert(shortened(doubt));
            }
        }
    }

    /// A count covers the time since the start of the acquisition. It only
    /// spares the recordings before it if every skip was located by then.
    fn count(&mut self, at: Position, index: NonZeroU64, counts: &SkippedFrameTriggers) {
        let name = &counts.camera_id;
        let Some(camera) = self.camera(name) else {
            return;
        };
        let Some(acquisition) = self.acquisition(index) else {
            return;
        };
        acquisition.counted.insert(camera);
        let missing = counts
            .generated_frame_triggers
            .checked_sub(counts.delivered_frames);
        let located = acquisition.located.get(&camera);
        let located = located.map_or(0, |located| located.skipped);
        let doubt = match missing {
            // It contradicts the fault itself, which is no reason for trust.
            None | Some(0) => format!(
                "{at} says that camera {name} skipped Frame Triggers in acquisition \
                 {index}, but its counts do not show it"
            ),
            Some(missing) if missing > located => format!(
                "camera {name} skipped {} in acquisition {index}, as {at} counts, and \
                 nothing tells which recordings that affects",
                plural(missing, "Frame Trigger", "Frame Triggers")
            ),
            Some(_) => return,
        };
        acquisition.everywhere.get_or_insert(shortened(doubt));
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
            // The reason only explains the facts, and other words can do that too.
            (acquisition, format!("{:?}", fault.evidence)).hash(&mut hasher);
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
    /// How many recordings were judged up to this time, before all others.
    fn judged_by(&self, time: HostNanos) -> usize {
        self.judged.partition_point(|(_, latest)| *latest <= time)
    }

    /// Those from this place on. They need no further doubt.
    fn take_judged(&mut self, from: usize, doubt: Doubt) -> Vec<(usize, Doubt)> {
        let from = from.min(self.judged.len());
        // Others can take their places, and no reading was after those.
        for covered in self.covered.values_mut() {
            *covered = from.min(*covered);
        }
        let taken = self.judged.drain(from..);
        taken.map(|(recording, _)| (recording, doubt)).collect()
    }
}

/// Not known of a frame is not above.
fn is_above<T: PartialOrd>(value: Option<T>, last: Option<T>) -> bool {
    value.zip(last).is_some_and(|(value, last)| value > last)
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

#[cfg(test)]
mod tests {
    use super::*;
    use cam_recorder_events::Decoded;

    /// The settings of the session are missing if there are so many.
    #[test]
    fn more_cameras_than_can_be_compared_raise_doubt() {
        let mut faults = Faults::default();
        for number in 0..MAX_CAMERAS {
            assert_eq!(faults.camera(&format!("SYN-{number}")), Some(number));
        }
        assert_eq!(faults.camera("SYN-1"), Some(1));
        assert_eq!(faults.doubt(NonZeroU64::MIN), None);
        assert_eq!(faults.camera("SYN-MORE"), None);
        assert!(faults.doubt(NonZeroU64::MIN).is_some());

        let mut faults = Faults::default();
        assert_eq!(faults.camera(&"S".repeat(MAX_ID_BYTES)), Some(0));
        assert_eq!(faults.camera(&"S".repeat(MAX_ID_BYTES + 1)), None);
        assert!(faults.doubt(NonZeroU64::MIN).is_some());
    }

    /// A damaged log can repeat a line without end.
    #[test]
    fn more_acquisitions_than_can_be_compared_raise_doubt() {
        let mut faults = Faults::default();
        let mut judge = |acquisition| {
            let acquisition = NonZeroU64::new(acquisition).unwrap();
            faults.judged(0, acquisition, HostNanos(7));
            faults.doubt(NonZeroU64::MIN).is_some()
        };
        assert!(!(1..=4096).any(&mut judge));
        assert!(!judge(4096));
        assert!(judge(4097));
    }

    #[test]
    fn a_reading_does_not_spare_a_recording_that_takes_the_place_of_another() {
        let first = NonZeroU64::MIN;
        let line = |time| Record {
            name: String::new(),
            monotonic_ns: HostNanos(time),
            acquisition_index: first,
            configuration_revision: 0,
            body: Decoded::Unknown,
            fields: serde_json::Map::new(),
        };
        let reading = serde_json::json!({"error": null, "unavailable": {"SYN-A": []},
            "unavailable_reasons": {}, "raw_diagnostics": {}});
        let reading = serde_json::from_value(reading).unwrap();
        let at = Position {
            line: 9,
            time: None,
        };
        let mut faults = Faults::default();
        faults.judged(0, first, HostNanos(10));
        faults.read(&line(20), &reading);
        // A reading that is only written later spares no less.
        faults.read(&line(5), &reading);
        assert_eq!(faults.acquisitions[&first].covered.values().max(), Some(&1));
        assert_eq!(faults.happened(at, &line(5)), [(0, Doubt::Earlier(at))]);
        faults.judged(1, first, HostNanos(30));
        let rose = faults.rose(at, &line(40), "SYN-A", ["overflow_count"]);
        assert_eq!(rose, [(1, Doubt::BeforeReading(at))]);
    }

    #[test]
    fn a_repeated_verdict_does_not_need_more_memory() {
        let mut faults = Faults::default();
        for _ in 0..10_000 {
            assert_eq!(faults.judged(3, NonZeroU64::MIN, HostNanos(7)), None);
        }
        assert_eq!(faults.acquisitions[&NonZeroU64::MIN].judged.len(), 1);
    }
}
