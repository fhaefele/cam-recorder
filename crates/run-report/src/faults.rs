//! What the faults in a log mean for its recordings.
//!
//! A fault is only harmless for a recording if it is known that it happened
//! after the frames of that recording. Everything else raises doubt.

use cam_recorder_events::{
    EventBody, Fault, FaultEvidence, FrameLoss, HostNanos, Record, SkippedFrameTriggers,
};
use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    fmt,
    hash::{DefaultHasher, Hash, Hasher},
    num::NonZeroU64,
};

/// The recorder reads the transport counters once per second. A fault that it
/// finds there can be about frames from before the reading, and the reading and
/// the lines of the log need some time as well. A recording that was judged this
/// long before such a fault can therefore be affected.
const COUNTER_DELAY_NS: u64 = 2_000_000_000;

/// Distinct faults that are remembered to recognise a repeated one.
const MAX_KNOWN: usize = 4096;
const MAX_ACQUISITIONS: usize = 4096;
const MAX_CAMERAS: usize = 64;
const MAX_ID_BYTES: usize = 512;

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
    /// It was judged after this line with a fault of the same acquisition. All
    /// groups of frames can be shifted from then on.
    AfterFault { line: u64 },
    /// This line with a transport fault came shortly after it was judged.
    BeforeCounters { line: u64 },
}

impl fmt::Display for Doubt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AfterFault { line } => write!(
                f,
                "it was called valid after the fault in line {line}, and the cameras were not \
                 started again between them"
            ),
            Self::BeforeCounters { line } => write!(
                f,
                "line {line} tells of a transport fault less than {} seconds after it was called \
                 valid, and the counters are not read more often",
                COUNTER_DELAY_NS / 1_000_000_000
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
}

#[derive(Debug, Default)]
struct Acquisition {
    /// Why no recording of the acquisition is beyond doubt.
    everywhere: Option<String>,
    /// The line of the first fault.
    first: Option<u64>,
    /// How many Frame Triggers each camera skipped in known groups of frames.
    located: BTreeMap<String, u64>,
    /// The recordings that were judged a short time ago.
    judged: VecDeque<(usize, HostNanos)>,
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
        now: HostNanos,
    ) -> Option<Doubt> {
        let acquisition = self.acquisition(acquisition)?;
        let is_old = |then: HostNanos| now.0.saturating_sub(then.0) > COUNTER_DELAY_NS;
        while acquisition.judged.front().is_some_and(|one| is_old(one.1)) {
            acquisition.judged.pop_front();
        }
        acquisition.judged.push_back((recording, now));
        acquisition.first.map(|line| Doubt::AfterFault { line })
    }

    /// Notes a frame that did not arrive intact.
    pub(crate) fn lost_frame(&mut self, line: u64, record: &Record, body: &EventBody) {
        if matches!(body, EventBody::FrameLoss(FrameLoss::Observed(_)))
            && let Some(acquisition) = self.acquisition(record.acquisition_index)
        {
            acquisition.first.get_or_insert(line);
        }
    }

    /// Takes a fault. Returns whether it is new, and the recordings that it can
    /// be about although they were judged before.
    pub(crate) fn observe(
        &mut self,
        line: u64,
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
        let hidden = format!("line {line} tells of a fault that has no line of its own");
        if place == Place::Session {
            self.doubt_everything(hidden);
            return (true, Vec::new());
        }
        let Some(acquisition) = self.acquisition(index) else {
            return (true, Vec::new());
        };
        acquisition.first.get_or_insert(line);
        if place == Place::Acquisition {
            acquisition.everywhere.get_or_insert(hidden);
        }
        let mut before = Vec::new();
        match &fault.evidence {
            FaultEvidence::Transport(_) => {
                let now = record.monotonic_ns.0;
                let recent = acquisition.judged.drain(..);
                let recent =
                    recent.filter(|(_, then)| now.saturating_sub(then.0) <= COUNTER_DELAY_NS);
                before.extend(recent.map(|(one, _)| (one, Doubt::BeforeCounters { line })));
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
                acquisition.count(line, index, counts);
            }
            FaultEvidence::Other { kind, .. } => {
                let doubt = format!(
                    "line {line} tells of a fault that this version does not know: {}",
                    crate::problems::shortened(kind.clone())
                );
                acquisition.everywhere.get_or_insert(doubt);
            }
        }
        (true, before)
    }

    fn doubt_everything(&mut self, reason: String) {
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
    fn count(&mut self, line: u64, index: NonZeroU64, counts: &SkippedFrameTriggers) {
        let camera = &counts.camera_id;
        let missing = counts
            .generated_frame_triggers
            .checked_sub(counts.delivered_frames);
        let located = self.located.get(camera).copied().unwrap_or_default();
        let doubt = match missing {
            // It contradicts the fault itself, which is no reason for trust.
            None | Some(0) => format!(
                "line {line} says that camera {camera} skipped Frame Triggers in acquisition \
                 {index}, but its counts do not show it"
            ),
            Some(missing) if missing > located => format!(
                "camera {camera} skipped {missing} Frame Triggers in acquisition {index} \
                 (line {line}), and nothing tells for each of them which recordings it affects"
            ),
            Some(_) => return,
        };
        self.everywhere
            .get_or_insert(crate::problems::shortened(doubt));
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
