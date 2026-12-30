//! What the faults in a log mean for its recordings.
//!
//! A fault is only harmless for a recording if it is known that it happened
//! after the frames of that recording. Everything else raises doubt.

use crate::{
    clock::Position,
    counters::{self, Counter, Level, Moment, Reading, Told},
    history::MAX_ID_BYTES,
    logged_settings::Corroboration,
    problems::{plural, shortened},
    timing::Totals,
};
use cam_recorder_events::{
    AcquisitionStopped, CaptureComplete, CorrespondenceFault, EventBody, Fault, FaultEvidence,
    FrameIdSource, FrameLoss, FrameStatus, HostNanos, IntegrityCounters, Record,
    SkippedFrameTriggers, StopReason, TransportCounters,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fmt,
    hash::{DefaultHasher, Hash, Hasher},
    num::NonZeroU64,
};

/// Four cameras for more than three days at one recovery every 12 seconds.
/// Each camera needs seven counter histories in each acquisition.
const MAX_CAMERA_ACQUISITIONS: usize = 4 * 24_000;
/// Faults remembered in addition to those that caused recoveries.
const EXTRA_FAULTS: usize = 4096;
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
    /// It ended after a counter rose in the same acquisition.
    AfterRise(Position),
    /// A transport counter rose, and it was not read between the end of the
    /// recording and this line. The rise can be older than the recording.
    BeforeReading(Position),
    /// One counter was covered before it rose, but another still
    /// lacked a dated sample at publication.
    MissingCoverage(Position),
    /// A counter rose, and no line tells when.
    Untold(Position),
    /// A fault was written after the recording ended, but has an earlier time.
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
            Self::MissingCoverage(at) => write!(
                f,
                "{at} tells of a transport fault and the log does not show that every counter \
                 covered the last image before publication"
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
    pub(crate) acquisitions_omitted: bool,
    /// Why no recording of the session is beyond doubt.
    everywhere: Option<String>,
    /// The names of all cameras. There are at most [`MAX_CAMERAS`], and
    /// everything else only has their numbers.
    cameras: Vec<String>,
    /// The cameras of faults that can be from any acquisition.
    blamed: BTreeSet<Camera>,
    /// The latest end of a recording in [`Acquisition::ended`].
    latest_end: Option<HostNanos>,
}

/// How far every loss counter was covered by explicitly dated readings.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Coverage {
    through: HostNanos,
    same_turn: bool,
}

#[derive(Debug, Default)]
struct Acquisition {
    /// Why no recording of the acquisition is beyond doubt.
    everywhere: Option<String>,
    /// Where a counter rose for the first time. No request is accepted after a
    /// fault, so only recordings before a fault can be valid, but the line of
    /// this one can be missing.
    first: Option<Position>,
    /// How far all counters had been checked before the first rise.
    covered_before_rise: Option<HostNanos>,
    /// The cameras that its faults name.
    blamed: BTreeSet<Camera>,
    /// Full windows can overlap, so their lengths cannot be added.
    longest_capture: u64,
    /// None until the first correspondence fault, even an unexplained one.
    located: Option<Located>,
    /// There is one final pulse count for the whole acquisition.
    generated: Option<u64>,
    /// Final deliveries of cameras named by a skip count, including
    /// images that the driver lost.
    counted: BTreeMap<Camera, u64>,
    conflicting_counts: bool,
    /// The recordings without a doubt that ended before the first rise. Each has
    /// the latest end up to it, because two threads can write lines in another
    /// order than their times.
    ended: Vec<Ended>,
    // Keep the large histories out of the unused slots of the tree.
    levels: BTreeMap<(Camera, Counter), Box<Level>>,
    /// The last successful reading of the counters.
    reading: Option<Reading>,
    /// Explicit sample times in the order the camera process took them.
    last_sample: Option<HostNanos>,
    invalid_sample_times: bool,
    /// A line tells of a fault or a lost frame itself.
    has_fault: bool,
    /// The session was stopped for a fault.
    stopped: Option<Position>,
    /// A line tells of a frame that did not arrive intact.
    has_loss: bool,
    /// The cameras that such lines name.
    lossy: BTreeSet<Camera>,
    /// Losses cannot be spent twice or moved between cameras.
    observed_losses: BTreeMap<Camera, LossReports>,
    /// The cameras whose frame numbers had a gap.
    gappy: BTreeSet<Camera>,
    /// At least so much was counted since the cameras were started.
    totals: BTreeMap<Camera, Totals>,
}

#[derive(Debug, Default)]
struct Located {
    /// Cameras with a corroborated skip.
    cameras: BTreeSet<Camera>,
    /// Every camera contributed to the group, including the references.
    group: Vec<GroupImage>,
    minimum_frames: u64,
    losses: Option<u64>,
}

/// An integrity fault and an observed loss can name the same image. A gap
/// before that image and a failure of the image itself are separate losses.
#[derive(Debug, Default)]
struct LossReports {
    numbered: BTreeMap<u64, NumberedLoss>,
    observed: WithoutNumber,
    faults: WithoutNumber,
    uncertain: bool,
}

enum LossSource {
    Observed,
    Fault,
}

#[derive(Debug, Default)]
struct WithoutNumber {
    dropped: u64,
    failed: u64,
}

#[derive(Debug, Default)]
struct NumberedLoss {
    gap_before: u64,
    failed: bool,
}

#[derive(Clone, Copy, Debug, Default)]
struct ImageLosses {
    gaps: u64,
    unseen: u64,
    unnumbered: u64,
    numbered: u64,
}

impl LossReports {
    fn numbered(&mut self, number: u64) -> Option<&mut NumberedLoss> {
        // This is supplementary evidence in a bounded report. If keeping
        // more IDs would be necessary, do not clear a recording by a skip.
        const LIMIT: usize = 32;
        if self.numbered.len() >= LIMIT && !self.numbered.contains_key(&number) {
            self.uncertain = true;
            return None;
        }
        Some(self.numbered.entry(number).or_default())
    }

    fn report(&mut self, status: &FrameStatus, number: Option<u64>, source: LossSource) {
        let dropped = *status == FrameStatus::Dropped;
        let Some(number) = number else {
            // A driver drop at the end consumes a delivery without another
            // observation or DMA number. A failed buffer is an observation.
            let counts = match source {
                LossSource::Observed => &mut self.observed,
                LossSource::Fault => &mut self.faults,
            };
            if dropped {
                counts.dropped += 1;
            } else {
                counts.failed += 1;
            }
            return;
        };
        if let Some(loss) = self.numbered(number) {
            if dropped {
                loss.gap_before = loss.gap_before.max(1);
            } else {
                loss.failed = true;
            }
        }
    }

    fn discontinuity(&mut self, previous: Option<u64>, number: Option<u64>) {
        let Some((before, after)) = previous.zip(number) else {
            self.uncertain = true;
            return;
        };
        let gap = after.saturating_sub(before).saturating_sub(1);
        if gap == 0 {
            self.uncertain = true;
        } else if let Some(loss) = self.numbered(after) {
            loss.gap_before = loss.gap_before.max(gap);
        }
    }

    fn counts(&self) -> Option<ImageLosses> {
        if self.uncertain {
            return None;
        }
        let mut counts = ImageLosses {
            unnumbered: self.observed.failed.max(self.faults.failed),
            unseen: self.observed.dropped.max(self.faults.dropped),
            ..ImageLosses::default()
        };
        for loss in self.numbered.values() {
            counts.gaps = counts.gaps.checked_add(loss.gap_before)?;
            counts.numbered += u64::from(loss.failed);
        }
        Some(counts)
    }
}

/// Numbers are specific to one camera. Only their differences can be compared.
#[derive(Debug, Default)]
struct GroupImage {
    camera: Camera,
    number: u64,
    last: Option<u64>,
    observed: Option<u64>,
}

impl Located {
    /// The first doubtful group follows the same complete groups on all cameras.
    /// Each camera may start numbering at a different nonnegative value.
    fn minimum_losses(&self, acquisition: &Acquisition) -> Option<u128> {
        let mut most = u64::MAX;
        let mut bounds = Vec::new();
        let mut losses = 0;
        for image in &self.group {
            let camera = &image.camera;
            let number = image.number;
            let reports = acquisition.observed_losses.get(camera);
            let named = match reports {
                Some(reports) => reports.counts()?,
                None => ImageLosses::default(),
            };
            let newest = reports.and_then(|reports| reports.numbered.keys().next_back().copied());
            if let (Some(last), Some(known)) = (image.last, newest)
                && last < known
            {
                return None;
            }
            let span = match image.last.or(newest) {
                Some(last) => last.checked_sub(number)?,
                None => 0,
            };
            // The common prefix includes this image. Both the prefix and all
            // subsequent DMA numbers (including gaps) must fit the deliveries.
            most = most.min(number.saturating_add(1));
            if let Some(total) = acquisition.delivery_limit(camera) {
                let numbered = total.checked_sub(named.unseen)?;
                most = most.min(numbered.checked_sub(span)?);
                if let Some(observed) = image.observed
                    && observed.checked_add(named.gaps)? > numbered
                {
                    return None;
                }
            }
            if let Some(n) = image.observed {
                // A later final number itself needs at least one observation.
                most = most.min(n.checked_sub(u64::from(span > 0))?);
            }
            losses += u128::from(named.gaps)
                + u128::from(named.unseen)
                + u128::from(named.numbered)
                + u128::from(named.unnumbered);
            if let (Some(n), Some(_)) = (image.observed, image.last) {
                // A failed image with a number contributes to both sides.
                // Only an unnumbered failure can add an observation without
                // advancing the number. A gap has the opposite effect.
                let position = i128::from(n) + i128::from(named.gaps) - i128::from(span);
                bounds.push([position - i128::from(named.unnumbered), position]);
            }
        }
        if most < self.minimum_frames {
            return None;
        }
        if bounds.is_empty() {
            return Some(losses);
        }
        // The extra losses are the distances to these intervals. A median of
        // their endpoints minimizes the sum. Clamp it to the feasible prefix.
        let mut sorted = bounds.as_flattened().to_vec();
        sorted.sort_unstable();
        let middle = sorted[sorted.len() / 2];
        let common = middle.clamp(i128::from(self.minimum_frames), i128::from(most));
        for interval in bounds {
            losses += common.abs_diff(common.clamp(interval[0], interval[1]));
        }
        Some(losses)
    }
}

/// The receipt of the last image or why it cannot be used.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Receipt {
    Legacy,
    At(HostNanos),
    Invalid,
}

impl Receipt {
    /// A prefix must be covered by one kind of evidence. A mixture
    /// cannot become provable by adding another recording.
    fn together(self, next: Self) -> Self {
        match (self, next) {
            (Self::Legacy, Self::Legacy) => Self::Legacy,
            (Self::At(one), Self::At(two)) => Self::At(one.max(two)),
            _ => Self::Invalid,
        }
    }
}

/// The latest end and receipt up to and including this recording.
#[derive(Debug)]
struct Ended {
    recording: usize,
    logged: HostNanos,
    receipt: Receipt,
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

/// Whether there was a fault or a lost frame at the time of an event or before it,
/// after which no recording of the acquisition is valid.
fn is_after_fault(body: &EventBody) -> bool {
    stops_for_fault(body)
        || matches!(body, EventBody::FrameLoss(FrameLoss::Observed(_)))
        || in_event(body)
            .iter()
            .any(|(_, place)| *place != Place::Session)
}

fn stops_for_fault(body: &EventBody) -> bool {
    matches!(body, EventBody::ShutdownRequested(stop) if stop.reason == StopReason::IntegrityFault)
}

impl Faults {
    /// Why no recording of an acquisition is beyond doubt.
    pub(crate) fn doubt(&self, acquisition: NonZeroU64) -> Option<&str> {
        let of_acquisition = || self.acquisitions.get(&acquisition)?.everywhere.as_deref();
        self.everywhere.as_deref().or_else(of_acquisition)
    }

    /// Only a consistent count establishes a skip. Timing can locate it,
    /// but a delayed transfer alone can give the same timing incident.
    pub(crate) fn skipping_cameras(&self, acquisition: Option<NonZeroU64>) -> BTreeSet<&str> {
        let first = acquisition.unwrap_or(NonZeroU64::MIN);
        let last = acquisition.unwrap_or(NonZeroU64::MAX);
        let meant = self.acquisitions.range(first..=last);
        self.names(meant.flat_map(|(_, one)| one.counted.keys()))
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

    /// Only readings logged strictly before publication can settle a
    /// counter that was still missing at the first rise.
    pub(crate) fn covered_until(
        &self,
        acquisition: NonZeroU64,
        cameras: &BTreeSet<String>,
        before: HostNanos,
    ) -> Option<HostNanos> {
        self.coverage_at(acquisition, cameras, before)
            .filter(|coverage| !coverage.same_turn)
            .map(|coverage| coverage.through)
    }

    /// The recorder can process several reports on one turn. It logs
    /// each fault before its own report, so a preceding line with the
    /// same log time can still give an earlier, dated sample.
    pub(crate) fn coverage_at(
        &self,
        acquisition: NonZeroU64,
        cameras: &BTreeSet<String>,
        before: HostNanos,
    ) -> Option<Coverage> {
        let acquisition = self.acquisitions.get(&acquisition)?;
        let mut through = None;
        let mut same_turn = false;
        for name in cameras {
            let camera = self.cameras.iter().position(|known| known == name)?;
            for counter in Counter::all().filter(|one| one.proves_loss()) {
                let level = acquisition.levels.get(&(camera, counter))?;
                let sample = level.covered?;
                if sample >= before || level.read.is_some_and(|reading| reading.logged > before) {
                    return None;
                }
                same_turn |= level.read.is_some_and(|reading| reading.logged == before);
                through = Some(sample.min(through.unwrap_or(sample)));
            }
        }
        through.map(|through| Coverage { through, same_turn })
    }

    /// A rise after the last image can be reported while the writer
    /// still waits for an unrelated counter. Only that other counter may
    /// catch up before publication. The risen one was checked in `rose`.
    pub(crate) fn unsettled(&self, index: NonZeroU64, receipt: Receipt) -> Option<Doubt> {
        let acquisition = self.acquisitions.get(&index)?;
        let at = acquisition.first?;
        let missing = match receipt {
            // The very first dated report can follow its own fault. Only
            // the complete acquisition tells whether it was an old log.
            Receipt::Legacy => acquisition.last_sample.is_some(),
            Receipt::At(received) => Some(received) >= acquisition.covered_before_rise,
            Receipt::Invalid => true,
        };
        missing.then_some(Doubt::MissingCoverage(at))
    }

    /// A summary can give an earlier upper bound for the counter
    /// snapshots than the capture-complete line that follows it.
    pub(crate) fn snapshot(&self, index: NonZeroU64, time: HostNanos) -> Moment {
        let reading = self
            .acquisitions
            .get(&index)
            .and_then(|acquisition| acquisition.reading)
            .filter(|reading| reading.logged < time);
        Moment {
            time: Some(time),
            reading,
            latest: Some(time),
        }
    }

    /// Notes the end of a capture. The recording comes back from
    /// [`tell`](Self::tell) or [`happened`](Self::happened) if a later line raises
    /// doubt.
    pub(crate) fn ended(
        &mut self,
        recording: usize,
        acquisition: NonZeroU64,
        time: HostNanos,
        receipt: Receipt,
    ) -> Option<Doubt> {
        let acquisition = self.acquisition(acquisition)?;
        if let Some(first) = acquisition.first {
            return Some(Doubt::AfterRise(first));
        }
        let before = acquisition.ended.last();
        let logged = before.map_or(time, |end| time.max(end.logged));
        let receipt = before.map_or(receipt, |end| end.receipt.together(receipt));
        acquisition.ended.push(Ended {
            recording,
            logged,
            receipt,
        });
        self.latest_end = self.latest_end.max(Some(logged));
        None
    }

    /// Notes which counters were read. The recorder tells of a fault that it
    /// finds in them before.
    pub(crate) fn read(&mut self, record: &Record, reading: &IntegrityCounters) {
        // Older logs use the event time only for the historical comparison
        // against capture-complete. A bad date cannot fall back to that time.
        let time = record.monotonic_ns;
        let valid = if let Some(sample) = reading.sampled_at_ns {
            let Some(acquisition) = self.acquisition(record.acquisition_index) else {
                return;
            };
            // One observer serializes samples after the initial reading.
            // Delivery may lag, but a sample cannot predate its predecessor.
            let previous = acquisition.last_sample.replace(sample);
            let valid = sample.0 != 0 && sample <= time && previous <= Some(sample);
            acquisition.invalid_sample_times |= !valid;
            valid
        } else {
            true
        };
        for (camera, counter, has_value) in counters::read(reading) {
            if let Some(camera) = self.camera(camera)
                && let Some(acquisition) = self.acquisition(record.acquisition_index)
            {
                let level = acquisition.levels.entry((camera, counter)).or_default();
                if has_value {
                    level.read = valid.then_some(Reading {
                        logged: time,
                        through: reading.sampled_at_ns.unwrap_or(time),
                    });
                    acquisition.reading = level.read;
                }
                if has_value || level.read.is_none() {
                    level.covered = reading.sampled_at_ns.filter(|_| valid);
                }
            }
        }
    }

    /// Notes the time of an event if it tells of a fault or a lost frame. Returns the
    /// recordings that ended later although their lines come first.
    pub(crate) fn happened(
        &mut self,
        at: Position,
        record: &Record,
        body: &EventBody,
    ) -> Vec<(usize, Doubt)> {
        if !is_after_fault(body) {
            return Vec::new();
        }
        let observed = match body {
            EventBody::FrameLoss(FrameLoss::Observed(loss)) => {
                self.camera(&loss.camera_id).map(|camera| (camera, loss))
            }
            _ => None,
        };
        if let Some(acquisition) = self.acquisition(record.acquisition_index) {
            if let Some((camera, loss)) = observed {
                acquisition
                    .observed_losses
                    .entry(camera)
                    .or_default()
                    .report(&loss.status, loss.frame_id, LossSource::Observed);
            }
            if stops_for_fault(body) {
                acquisition.stopped.get_or_insert(at);
            } else {
                acquisition.has_fault = true;
            }
        }
        let time = Some(record.monotonic_ns);
        if time >= self.latest_end {
            return Vec::new();
        }
        // The line can have been written after the cameras were started again.
        let mut affected = Vec::new();
        for acquisition in self.acquisitions.values_mut() {
            affected
                .extend(acquisition.take_ended(Doubt::Earlier(at), |end| Some(end.logged) <= time));
        }
        self.latest_end = time;
        affected
    }

    /// Notes the end of the log. The line of a fault can come after the one that
    /// tells that the session stops for it.
    pub(crate) fn finish(&mut self) {
        for acquisition in self.acquisitions.values_mut() {
            acquisition.check_skip_counts();
            // The first contradictory date can come in the report of
            // the rise itself, after its effect was provisionally judged.
            if let Some(at) = acquisition.first
                && acquisition.invalid_sample_times
            {
                acquisition.everywhere.get_or_insert_with(|| format!(
                    "the transport counter sample times are inconsistent, so the rise at {at} may concern this recording"
                ));
            }
            if !acquisition.gaps_explained() {
                acquisition.everywhere.get_or_insert_with(|| {
                    "the camera timing counts gaps in the frame IDs, but no line tells of the lost frames".into()
                });
            }
            if let Some(at) = acquisition.stopped.filter(|_| !acquisition.has_fault) {
                acquisition.everywhere.get_or_insert(hidden(at));
            }
        }
    }

    /// Notes that all counts can begin again. The frame numbers of a fault need no
    /// such note, because the recorder does not start the cameras again after a
    /// fault without a new acquisition.
    pub(crate) fn restarted(&mut self, record: &Record) {
        if let Some(acquisition) = self.acquisitions.get_mut(&record.acquisition_index) {
            acquisition.totals.clear();
            acquisition.longest_capture = 0;
            let levels = acquisition.levels.values_mut();
            levels.for_each(|level| level.restart(record.monotonic_ns));
        }
    }

    /// Takes the values of a camera that a line tells. Whatever the line is about,
    /// a rise is only explained if it names this very counter as having risen.
    /// `end` is that of the recording that the values are about, with its
    /// acquisition. Without it they are from now. A reading at a later time says
    /// nothing about them, even if its line comes first.
    ///
    /// Returns the rises that no line explains, and the recordings that ended
    /// after the last time when a counter that rose was certainly the same.
    pub(crate) fn tell(
        &mut self,
        at: Position,
        record: &Record,
        (name, values): (&str, &TransportCounters),
        told: &Told,
        end: Option<(NonZeroU64, Moment)>,
        coverage: Option<Coverage>,
    ) -> (Vec<String>, Vec<(usize, Doubt)>) {
        let (mut unexplained, mut affected) = (Vec::new(), Vec::new());
        let (now, time) = (record.acquisition_index, Some(record.monotonic_ns));
        let index = end.map_or(now, |(index, _)| index);
        let Some(camera) = self.camera(name) else {
            return (unexplained, affected);
        };
        let is_earlier = |reading: &Reading| Some(reading.logged) < time;
        if let Some(acquisition) = self.acquisition(index) {
            let reading = acquisition.reading.filter(is_earlier);
            let latest = time;
            let mut from = end.map_or(
                Moment {
                    time,
                    reading,
                    latest,
                },
                |(_, end)| end,
            );
            if told.is_after {
                from.latest = time;
            }
            for counter in Counter::all() {
                let level = acquisition.levels.entry((camera, counter)).or_default();
                let read = level.read.filter(is_earlier);
                let value = counter.of(values);
                let found = value.and_then(|value| level.take(counter, value, from));
                // Even an overflow with no numeric value can invalidate a recording.
                if told.rose(counter) {
                    // Preserve the line ordering, even if a late line gives
                    // a sample from before the fault. The sample, not the
                    // time the event was logged, limits what was checked.
                    let dated = level.covered.is_some() && told.increased(counter);
                    let through = read.map(|reading| reading.through);
                    let covered = coverage.filter(|coverage| {
                        dated
                            && (!coverage.same_turn
                                || counter.proves_loss() && level.read.is_some())
                    });
                    affected.extend(acquisition.rose(
                        at,
                        through,
                        Doubt::BeforeReading(at),
                        covered,
                    ));
                } else if let Some((known, reading)) = found.filter(|_| counter.proves_loss()) {
                    affected.extend(acquisition.rose(at, reading, Doubt::Untold(at), None));
                    unexplained.push(format!(
                        "the value {} for {} of camera {name}, but no line before it tells of a \
                         change from {known}",
                        value.unwrap_or_default(),
                        counter.name()
                    ));
                }
            }
        }
        let is_unknown = told.has_unrecognized_counter();
        if let Some(acquisition) = self.acquisition(now) {
            if !unexplained.is_empty() {
                acquisition.blamed.insert(camera);
            }
            // The cameras can have been started again before the line was written.
            if is_unknown || index != now && !unexplained.is_empty() {
                affected.extend(acquisition.rose(at, None, Doubt::Untold(at), None));
            }
        }
        (unexplained, affected)
    }

    /// CaptureComplete can precede the verdict of a writer still at work.
    /// Any window cleared by a later skip must fit before its first group.
    pub(crate) fn captured(&mut self, event: &CaptureComplete) {
        let index = event.segment.capture_acquisition_index;
        for (camera, &images) in &event.frame_counts {
            self.go_on(index, camera, Totals::of_frames(images));
        }
        if let Some(acquisition) = self.acquisitions.get_mut(&index)
            && let Some(&frames) = event.frame_counts.values().max()
        {
            acquisition.longest_capture = acquisition.longest_capture.max(frames);
        }
    }

    pub(crate) fn longest_capture(&self, index: NonZeroU64) -> u64 {
        self.acquisitions
            .get(&index)
            .map_or(0, |one| one.longest_capture)
    }

    /// Check only observations that are present. A missing total is not zero.
    pub(crate) fn check_final_group(&mut self, index: NonZeroU64, stopped: &AcquisitionStopped) {
        let Some(acquisition) = self.acquisitions.get_mut(&index) else {
            return;
        };
        let Some(located) = &mut acquisition.located else {
            return;
        };
        // Keep only the measurements needed at the end of the log, when
        // counts reported later in a summary are also available.
        fn conflicts(known: &mut Option<u64>, next: Option<u64>) -> bool {
            next.is_some_and(|value| *known.get_or_insert(value) != value)
        }
        acquisition.conflicting_counts |=
            conflicts(&mut located.losses, Some(stopped.observation_losses));
        for image in &mut located.group {
            let name = &self.cameras[image.camera];
            let last = stopped.frame_ids.get(name).copied().filter(|_| {
                matches!(
                    stopped.frame_id_sources.get(name),
                    Some(FrameIdSource::SdkDmaNumber)
                )
            });
            acquisition.conflicting_counts |= conflicts(&mut image.last, last);
            acquisition.conflicting_counts |= conflicts(
                &mut image.observed,
                stopped.observed_counts.get(name).copied(),
            );
        }
    }

    /// Takes what was counted of a camera since its start. Returns whether nothing
    /// disappeared that a line before it counted.
    pub(crate) fn go_on(&mut self, acquisition: NonZeroU64, camera: &str, now: Totals) -> bool {
        let Some(camera) = self.camera(camera) else {
            return true;
        };
        let Some(acquisition) = self.acquisition(acquisition) else {
            return true;
        };
        if now.has_gap() {
            acquisition.gappy.insert(camera);
        }
        acquisition.totals.entry(camera).or_default().go_on(now)
    }

    /// Notes a frame of these cameras that did not arrive intact.
    pub(crate) fn lost_frame<'a>(
        &mut self,
        acquisition: NonZeroU64,
        cameras: impl IntoIterator<Item = &'a String>,
    ) {
        let cameras: Vec<_> = cameras
            .into_iter()
            .filter_map(|one| self.camera(one))
            .collect();
        if let Some(acquisition) = self.acquisition(acquisition) {
            acquisition.has_loss = true;
            acquisition.lossy.extend(cameras);
        }
    }

    /// Whether a line tells of a lost frame in an acquisition if there was one, and
    /// of one of each camera whose frame numbers have a gap.
    pub(crate) fn tell_losses(&mut self, acquisition: NonZeroU64, losses: u64) -> bool {
        self.acquisition(acquisition).is_none_or(|acquisition| {
            (losses == 0 || acquisition.has_loss) && acquisition.gaps_explained()
        })
    }

    /// Takes a fault. Returns whether it is new. The recordings before a rise of a
    /// counter come from [`tell`](Self::tell).
    pub(crate) fn observe(
        &mut self,
        at: Position,
        record: &Record,
        fault: &Fault,
        place: Place,
        corroborated: Corroboration<'_>,
    ) -> bool {
        let index = record.acquisition_index;
        let is_new = self.is_new(index, fault, place);
        if !is_new {
            // The same facts again can only be the same fault.
            return false;
        }
        if place == Place::Session {
            self.doubt_everything(hidden(at));
            return true;
        }
        let Some(acquisition) = self.acquisition(index) else {
            return true;
        };
        if place == Place::Acquisition {
            acquisition.everywhere.get_or_insert_with(|| hidden(at));
        }
        match &fault.evidence {
            // They are found in the frames that they are about.
            FaultEvidence::FailedObservation(frame)
            | FaultEvidence::DeliveryIdDiscontinuity(frame) => {
                self.lost_frame(index, [&frame.camera_id]);
                if let Some(camera) = self.camera(&frame.camera_id)
                    && let Some(acquisition) = self.acquisition(index)
                {
                    let losses = acquisition.observed_losses.entry(camera).or_default();
                    if matches!(fault.evidence, FaultEvidence::DeliveryIdDiscontinuity(_)) {
                        losses.discontinuity(frame.previous_frame_id, frame.frame_id);
                    } else {
                        losses.report(&frame.status, frame.frame_id, LossSource::Fault);
                    }
                }
            }
            FaultEvidence::MissingGroupMember { expected, observed } => {
                let missing = expected.iter().filter(|one| !observed.contains(one));
                self.lost_frame(index, missing);
            }
            FaultEvidence::AcquisitionError { .. } | FaultEvidence::InvalidObservation {} => {
                self.lost_frame(index, []);
            }
            FaultEvidence::Transport(_) => {}
            FaultEvidence::FrameTriggerCorrespondence(fault) => {
                self.locate(at, index, fault, corroborated)
            }
            FaultEvidence::SkippedFrameTriggers(counts) => self.count(at, index, counts),
            FaultEvidence::Other { kind, .. } => {
                let doubt = format!(
                    "{at} tells of a fault that this version does not know: {}",
                    shortened(kind.clone())
                );
                acquisition.everywhere.get_or_insert(doubt);
            }
        }
        true
    }

    /// Pairing stops at the first fault. Repeated reports of that fault
    /// have already been recognised by `is_new`. A different group cannot
    /// prove another skip or make an earlier uncertainty go away.
    fn locate(
        &mut self,
        at: Position,
        index: NonZeroU64,
        fault: &CorrespondenceFault,
        corroborated: Corroboration<'_>,
    ) {
        let cameras: BTreeSet<_> = corroborated
            .cameras
            .iter()
            .filter_map(|name| self.camera(name))
            .collect();
        let mut group = Vec::new();
        if !cameras.is_empty() {
            for (name, &number) in &fault.frame_ids {
                if let (Some(camera), Some(number)) = (self.camera(name), number) {
                    group.push(GroupImage {
                        camera,
                        number,
                        ..GroupImage::default()
                    });
                }
            }
        }
        let Some(acquisition) = self.acquisition(index) else {
            return;
        };
        if let Some(first) = &mut acquisition.located {
            if !cameras.is_empty()
                || first
                    .cameras
                    .iter()
                    .any(|id| acquisition.counted.contains_key(id))
            {
                acquisition.everywhere.get_or_insert_with(|| format!(
                    "{at} gives conflicting evidence about skipped Frame Triggers in acquisition {index}"
                ));
            }
            *first = Located::default();
        } else {
            acquisition.located = Some(Located {
                cameras,
                group,
                minimum_frames: corroborated.minimum_frames,
                losses: None,
            });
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
        let generated = counts.generated_frame_triggers;
        let delivered = counts.delivered_frames;
        let earlier = acquisition.generated.get_or_insert(generated);
        let before = acquisition.counted.entry(camera).or_insert(delivered);
        if *earlier != generated || *before != delivered || delivered >= generated {
            acquisition.conflicting_counts = true;
            return;
        }
        let missing = generated - delivered;
        let located = acquisition
            .located
            .as_ref()
            .is_some_and(|located| located.cameras.contains(&camera));
        if missing == 1 && located {
            return;
        }
        let doubt = format!(
            "camera {name} skipped {} in acquisition {index}, as {at} counts, and \
             nothing tells which recordings that affects",
            plural(missing, "Frame Trigger", "Frame Triggers")
        );
        acquisition.everywhere.get_or_insert(shortened(doubt));
    }

    pub(crate) fn doubt_everything(&mut self, reason: String) {
        self.everywhere.get_or_insert(reason);
    }

    fn acquisition(&mut self, index: NonZeroU64) -> Option<&mut Acquisition> {
        // The log can introduce more cameras even after reaching the limit.
        let limit = MAX_CAMERA_ACQUISITIONS / self.cameras.len().max(4);
        let count = self.acquisitions.len();
        if count > limit || count == limit && !self.acquisitions.contains_key(&index) {
            if !self.acquisitions_omitted {
                self.acquisitions_omitted = true;
                self.doubt_everything("the log has more acquisitions than can be compared".into());
            }
            return None;
        }
        Some(self.acquisitions.entry(index).or_default())
    }

    fn is_new(&mut self, acquisition: NonZeroU64, fault: &Fault, place: Place) -> bool {
        let hash = |acquisition: Option<NonZeroU64>| {
            let mut hasher = DefaultHasher::new();
            // The reason only explains the facts, and other words can do that too.
            // These kinds have hardly any facts, so it tells two faults apart.
            let has_facts = !matches!(
                fault.evidence,
                FaultEvidence::AcquisitionError { .. }
                    | FaultEvidence::InvalidObservation {}
                    | FaultEvidence::MissingGroupMember { .. }
            );
            let reason = (!has_facts).then_some(&fault.reason);
            (acquisition, format!("{:?}", fault.evidence), reason).hash(&mut hasher);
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
        // Allow a fault per camera at each restart. Each can have two entries.
        let restarts = self.acquisitions.len().saturating_sub(1);
        let limit = EXTRA_FAULTS + 4 * restarts;
        if self.known.len() >= 2 * limit {
            self.doubt_everything("the log has more faults than can be compared".into());
        } else {
            self.known.extend([here, anywhere]);
        }
        true
    }
}

impl Acquisition {
    /// A count from another camera still tells how many pulses were sent
    /// to this one. A located skip needs at least one of them to be missing.
    fn delivery_limit(&self, camera: &Camera) -> Option<u64> {
        if let Some(&delivered) = self.counted.get(camera) {
            return Some(delivered);
        }
        let generated = self.generated?;
        let missing = self
            .located
            .as_ref()
            .is_some_and(|group| group.cameras.contains(camera));
        Some(generated.saturating_sub(u64::from(missing)))
    }

    /// A final count can be repeated in a summary before or after the
    /// observed totals. The driver can have lost additional images, but
    /// the frames already observed must fit in the count.
    fn check_skip_counts(&mut self) {
        let impossible = self.totals.iter().any(|(camera, totals)| {
            self.delivery_limit(camera)
                .is_some_and(|limit| totals.observed_frames() > limit)
        }) || self.located.as_ref().is_some_and(|located| {
            located
                .minimum_losses(self)
                .is_none_or(|needed| located.losses.is_some_and(|n| needed > u128::from(n)))
        });
        if self.conflicting_counts || impossible {
            // Withdraw even a provisional attribution. Keep the raw
            // counts in the incidents for diagnosis.
            self.counted.clear();
            self.located = None;
            self.everywhere = Some(
                "the Frame Trigger and delivery evidence is inconsistent, so the pairing of the \
                 images is uncertain"
                    .into(),
            );
        }
    }

    fn gaps_explained(&self) -> bool {
        self.gappy.is_subset(&self.lossy)
    }

    /// Notes that a counter rose at some time after the `last` one when it was
    /// the same.
    fn rose(
        &mut self,
        at: Position,
        last: Option<HostNanos>,
        doubt: Doubt,
        covered: Option<Coverage>,
    ) -> impl Iterator<Item = (usize, Doubt)> {
        if self.first.is_none() {
            self.first = Some(at);
            self.covered_before_rise = covered.map(|coverage| coverage.through);
        }
        self.take_ended(doubt, move |end| match end.receipt {
            // Provisional until the last report of this acquisition.
            Receipt::Legacy => Some(end.logged) <= last,
            // Every counter needs a dated baseline. The one that rose
            // must itself have been read after the last image, before
            // this fault. A later report can never change that decision.
            Receipt::At(received) => covered.is_some_and(|coverage| {
                if coverage.same_turn {
                    // With a tied log time require every counter to have
                    // covered the last image before the rise itself.
                    received < coverage.through
                } else {
                    Some(received) < last
                }
            }),
            Receipt::Invalid => false,
        })
    }

    /// Remove the doubtful suffix. Each entry describes its entire prefix,
    /// so even out-of-order lines cannot give a second run of true values.
    fn take_ended(
        &mut self,
        doubt: Doubt,
        covered: impl Fn(&Ended) -> bool,
    ) -> impl Iterator<Item = (usize, Doubt)> {
        let from = self.ended.partition_point(covered);
        self.ended
            .drain(from..)
            .map(move |end| (end.recording, doubt))
    }
}

fn hidden(at: Position) -> String {
    format!("{at} tells of a fault that has no line of its own")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn final_numbers_allow_for_unnumbered_failures_and_missing_images() {
        let minimum = |images: &[(u64, Option<u64>, Option<u64>)]| {
            let group = images
                .iter()
                .enumerate()
                .map(|(camera, &(number, last, observed))| GroupImage {
                    camera,
                    number,
                    last,
                    observed,
                })
                .collect();
            let located = Located {
                minimum_frames: 15,
                group,
                ..Located::default()
            };
            located.minimum_losses(&Acquisition::default())
        };
        let one = |number, last, observed| minimum(&[(number, last, observed)]);
        let required = |last| one(41, Some(last), Some(900));
        assert_eq!(required(40), None);
        assert_eq!(required(898), Some(1));
        assert_eq!(required(899), Some(0));
        assert_eq!(required(926), Some(0));
        assert_eq!(required(928), Some(2));
        assert_eq!(one(41, None, Some(14)), None);
        assert_eq!(one(41, Some(40), None), None);
        assert_eq!(one(41, None, None), Some(0));
        assert_eq!(one(u64::MAX, Some(u64::MAX), Some(15)), Some(0));
        let images = [(41, Some(899), Some(900)), (41, Some(926), Some(900))];
        assert_eq!(minimum(&images), Some(27));
        let images = [(41, Some(899), Some(900)), (17, None, None)];
        assert_eq!(minimum(&images), Some(24));
        assert_eq!(one(41, Some(42), Some(15)), None);
        let extreme = [(41, Some(u64::MAX), Some(16)); 4];
        assert_eq!(minimum(&extreme), Some(4 * u128::from(u64::MAX - 42)));
    }

    #[test]
    fn a_gap_and_a_failure_can_belong_to_the_same_number() {
        let mut losses = LossReports::default();
        losses.report(&FrameStatus::Dropped, Some(99), LossSource::Observed);
        losses.report(&FrameStatus::Corrupt, Some(99), LossSource::Fault);
        losses.discontinuity(Some(96), Some(99));
        let counts = losses.counts().unwrap();
        assert_eq!((counts.gaps, counts.numbered), (2, 1));
        for n in 100..200 {
            losses.report(&FrameStatus::Corrupt, Some(n), LossSource::Fault);
        }
        assert!(losses.counts().is_none());
    }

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

    #[test]
    fn four_cameras_can_recover_every_twelve_seconds_for_three_days() {
        let mut faults = Faults::default();
        for number in 1..=1 + 3 * 24 * 3600 / 12 {
            let index = NonZeroU64::new(number).unwrap();
            for camera in ["A", "B", "C", "D"] {
                faults.go_on(index, camera, Totals::of_frames(100));
            }
            let fault = Fault {
                reason: format!("lost group {number}"),
                evidence: FaultEvidence::InvalidObservation {},
            };
            assert!(faults.is_new(index, &fault, Place::Here));
            assert!(!faults.is_new(index, &fault, Place::Session));
            assert_eq!(faults.doubt(index), None, "acquisition {number}");
        }
    }

    #[test]
    fn many_cameras_leave_room_for_fewer_acquisitions() {
        let cameras = |faults: &mut Faults| {
            for number in 0..64 {
                faults.camera(&format!("SYN-{number}"));
            }
        };
        let captures = |faults: &mut Faults, count| {
            for number in 1..=count {
                faults.ended(
                    0,
                    NonZeroU64::new(number).unwrap(),
                    HostNanos(7),
                    Receipt::Legacy,
                );
            }
        };
        let mut faults = Faults::default();
        cameras(&mut faults);
        captures(&mut faults, 1500);
        faults.ended(1, NonZeroU64::MIN, HostNanos(8), Receipt::Legacy);
        assert_eq!(faults.doubt(NonZeroU64::MIN), None);
        faults.ended(
            2,
            NonZeroU64::new(1501).unwrap(),
            HostNanos(9),
            Receipt::Legacy,
        );
        assert!(faults.doubt(NonZeroU64::MIN).is_some());
        assert_eq!(faults.acquisitions.len(), 1500);

        // A log can also go back and add cameras to earlier acquisitions.
        let mut faults = Faults::default();
        captures(&mut faults, 1501);
        assert_eq!(faults.doubt(NonZeroU64::MIN), None);
        cameras(&mut faults);
        assert!(faults.acquisition(NonZeroU64::MIN).is_none());
        assert!(faults.acquisitions_omitted);
    }
}
