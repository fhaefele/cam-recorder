//! What went wrong during a session, as far as its log tells.

use crate::{problems::shortened, tally::Tally};
use cam_recorder_events::{
    AcknowledgementPhase, EventBody, Fault, FaultEvidence, FrameLoss, Record, SkippedFrameTriggers,
};
use std::{
    collections::{BTreeMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
    num::NonZeroU64,
};

const MAX_KEPT: usize = 64;
/// Distinct faults that are remembered to recognise a repeated one.
const MAX_KNOWN: usize = 4096;
const MAX_ACQUISITIONS: usize = 4096;

/// One event that tells of a problem.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Incident {
    /// Counted from 1.
    pub line: u64,
    pub acquisition: NonZeroU64,
    /// The name of the event.
    pub event: &'static str,
    /// The kind of an integrity fault.
    pub kind: Option<String>,
    /// The serial numbers of the cameras that caused it, if the event tells.
    pub cameras: Vec<String>,
    /// The path that was reserved for the recording it is about.
    pub recording: Option<String>,
    pub description: String,
}

/// The first problems of a session, and how many there were for each camera.
#[derive(Clone, Debug, Default)]
pub struct Incidents {
    kept: Vec<Incident>,
    omitted: u64,
    by_camera: BTreeMap<String, Tally>,
    cameras_omitted: bool,
    serious: bool,
    known_faults: HashSet<u64>,
    acquisitions: BTreeMap<NonZeroU64, Skips>,
    too_many_acquisitions: bool,
}

/// What is known about skipped Frame Triggers in one acquisition.
#[derive(Clone, Debug, Default)]
struct Skips {
    /// By counting, with the line of the event.
    counted: BTreeMap<String, (u64, u64)>,
    /// By transfer times, so that the affected recordings are known.
    located: BTreeMap<String, u64>,
    /// The first line that tells of a fault but not of which.
    unreadable: Option<u64>,
}

impl Incidents {
    pub fn iter(&self) -> std::slice::Iter<'_, Incident> {
        self.kept.iter()
    }

    /// How many are not in [`iter`](Self::iter).
    pub fn omitted(&self) -> u64 {
        self.omitted
    }

    /// The kinds of integrity faults and lost frames by serial number.
    pub fn by_camera(&self) -> impl Iterator<Item = (&str, &Tally)> {
        self.by_camera
            .iter()
            .map(|(camera, kinds)| (camera.as_str(), kinds))
    }

    /// Whether there was more than a loss of comfort, such as of the preview.
    pub(crate) fn are_serious(&self) -> bool {
        self.serious
    }

    pub(crate) fn has_too_many_cameras(&self) -> bool {
        self.cameras_omitted
    }

    /// Why the recordings of an acquisition can have frames of different Frame
    /// Triggers in one group although nothing in them shows it.
    pub(crate) fn doubt(&self, acquisition: NonZeroU64) -> Option<String> {
        if self.too_many_acquisitions {
            return Some("the log has more faults than can be compared".into());
        }
        let skips = self.acquisitions.get(&acquisition)?;
        if let Some(line) = skips.unreadable {
            return Some(format!(
                "line {line} tells of a fault in acquisition {acquisition} that cannot be read"
            ));
        }
        let (camera, (missing, line)) = skips
            .counted
            .iter()
            .find(|(camera, (missing, _))| *missing > *skips.located.get(*camera).unwrap_or(&0))?;
        Some(format!(
            "camera {camera} skipped {missing} Frame Triggers in acquisition {acquisition} \
             (line {line}), and nothing tells for each of them which recordings it affects"
        ))
    }

    /// Notes an event with this name that has damaged facts.
    pub(crate) fn unreadable(&mut self, line: u64, record: &Record) {
        if !matches!(&*record.name, "integrity-fault" | "acquisition-stopped") {
            return;
        }
        if let Some(skips) = self.acquisition(record.acquisition_index) {
            skips.unreadable.get_or_insert(line);
        }
    }

    fn acquisition(&mut self, index: NonZeroU64) -> Option<&mut Skips> {
        if !self.acquisitions.contains_key(&index) && self.acquisitions.len() == MAX_ACQUISITIONS {
            self.too_many_acquisitions = true;
            return None;
        }
        Some(self.acquisitions.entry(index).or_default())
    }

    pub(crate) fn observe(&mut self, line: u64, record: &Record, body: &EventBody) {
        let mut add = |serious, description: String| {
            self.serious |= serious;
            let incident = Incident::new(line, record, body, description);
            self.keep(incident);
        };
        match body {
            EventBody::IntegrityFault(event) => {
                let recording = event.segment.as_ref();
                let recording = recording.map(|segment| segment.event_id.as_str());
                self.fault(line, record, body, recording, &event.fault);
            }
            EventBody::AcquisitionStopped(stopped) => {
                // Usually all of them had an event of their own.
                for fault in &stopped.integrity_faults {
                    self.fault(line, record, body, None, fault);
                }
            }
            EventBody::FrameLoss(FrameLoss::Observed(loss)) => {
                let description = loss
                    .error_description
                    .as_deref()
                    .unwrap_or("no reason given");
                let description = format!("a frame arrived as {}: {description}", loss.status);
                self.serious = true;
                self.count(&loss.camera_id, "frame-loss");
                let mut incident = Incident::new(line, record, body, description);
                incident.cameras = vec![shortened(loss.camera_id.clone())];
                self.keep(incident);
            }
            EventBody::Acknowledgement(event) => {
                let has_failed = event.phase == AcknowledgementPhase::LowFailed;
                match &event.failure {
                    Some(failure) if !event.repeated_failure => add(true, failure.clone()),
                    None if has_failed => add(true, "the output did not go low".into()),
                    _ => {}
                }
            }
            EventBody::WriterFailure(event) => add(true, event.error.clone()),
            EventBody::Failure(event) => {
                add(true, format!("{}: {}", event.error_type, event.message));
            }
            EventBody::CleanupFailure(event) => {
                add(true, format!("{}: {}", event.stage, event.message));
            }
            EventBody::RecoveryFailed(event) => add(true, event.message.clone()),
            EventBody::PreviewFailure(event) => add(false, event.message.clone()),
            EventBody::BoundaryUnavailable(event) => {
                add(false, format!("{}: {}", event.stage, event.message));
            }
            _ => {}
        }
    }

    fn fault(
        &mut self,
        line: u64,
        record: &Record,
        body: &EventBody,
        recording: Option<&str>,
        fault: &Fault,
    ) {
        self.serious = true;
        let mut hasher = DefaultHasher::new();
        (record.acquisition_index, format!("{fault:?}")).hash(&mut hasher);
        let is_new = !self.known_faults.contains(&hasher.finish());
        if !is_new && matches!(body, EventBody::AcquisitionStopped(_)) {
            return;
        }
        if self.known_faults.len() < MAX_KNOWN {
            self.known_faults.insert(hasher.finish());
        }
        let Described {
            kind,
            cameras,
            facts,
        } = describe(&fault.evidence);
        if is_new {
            self.remember_skips(line, record.acquisition_index, &fault.evidence);
        }
        for camera in &cameras {
            self.count(camera, &kind);
        }
        let description = match facts {
            Some(facts) => format!("{} ({facts})", fault.reason),
            None => fault.reason.clone(),
        };
        self.keep(Incident {
            kind: Some(shortened(kind)),
            cameras: cameras.into_iter().take(16).map(shortened).collect(),
            recording: recording.map(|path| shortened(path.into())),
            ..Incident::new(line, record, body, description)
        });
    }

    fn remember_skips(&mut self, line: u64, acquisition: NonZeroU64, evidence: &FaultEvidence) {
        let skipped: Vec<_> = match evidence {
            FaultEvidence::SkippedFrameTriggers(counts) => {
                vec![(counts.camera_id.clone(), missing(counts))]
            }
            FaultEvidence::FrameTriggerCorrespondence(fault) => {
                late_cameras(&fault.frame_intervals_ns, fault.frame_period_ns)
            }
            _ => return,
        };
        let Some(skips) = self.acquisition(acquisition) else {
            return;
        };
        let mut has_room = true;
        for (camera, missing) in skipped {
            if skips.counted.len() + skips.located.len() >= 64 || camera.len() > 512 {
                has_room = false;
            } else if matches!(evidence, FaultEvidence::SkippedFrameTriggers(_)) {
                // A later count includes the earlier ones.
                let most = skips.counted.entry(camera).or_insert((missing, line));
                if missing > most.0 {
                    *most = (missing, line);
                }
            } else {
                let located = skips.located.entry(camera).or_default();
                *located = located.saturating_add(missing);
            }
        }
        self.too_many_acquisitions |= !has_room;
    }

    fn count(&mut self, camera: &str, kind: &str) {
        let has_room = self.by_camera.len() < 64 && camera.len() <= 512;
        if has_room || self.by_camera.contains_key(camera) {
            self.by_camera.entry(camera.into()).or_default().add(kind);
        } else {
            self.cameras_omitted = true;
        }
    }

    fn keep(&mut self, incident: Incident) {
        if self.kept.len() < MAX_KEPT {
            self.kept.push(incident);
        } else {
            self.omitted += 1;
        }
    }
}

impl Incident {
    fn new(line: u64, record: &Record, body: &EventBody, description: String) -> Self {
        let recording = body.segment();
        Self {
            line,
            acquisition: record.acquisition_index,
            event: body.name(),
            kind: None,
            cameras: Vec::new(),
            recording: recording.map(|segment| shortened(segment.event_id.to_string())),
            description: shortened(description),
        }
    }
}

fn missing(counts: &SkippedFrameTriggers) -> u64 {
    // More frames than Frame Triggers contradict the fault itself. That is no
    // reason to trust the recordings.
    let missing = counts
        .generated_frame_triggers
        .checked_sub(counts.delivered_frames);
    missing.unwrap_or(u64::MAX).max(1)
}

/// The cameras that waited for more than one period, and for how many more.
fn late_cameras(intervals_ns: &BTreeMap<String, i64>, period_ns: u64) -> Vec<(String, u64)> {
    let Some(half) = std::num::NonZeroU64::new(period_ns.div_ceil(2)) else {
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

struct Described {
    kind: String,
    cameras: Vec<String>,
    facts: Option<String>,
}

fn describe(evidence: &FaultEvidence) -> Described {
    let described = |kind: &str, cameras, facts: String| Described {
        kind: kind.into(),
        cameras,
        facts: (!facts.is_empty()).then_some(facts),
    };
    match evidence {
        FaultEvidence::Transport(fault) => {
            let increments = fault.increments.iter();
            let increments = increments.map(|(counter, more)| format!("{counter} +{more}"));
            let facts = increments.collect::<Vec<_>>().join(", ");
            described("transport", vec![fault.camera_id.clone()], facts)
        }
        FaultEvidence::FailedObservation(fault) | FaultEvidence::DeliveryIdDiscontinuity(fault) => {
            let kind = match evidence {
                FaultEvidence::FailedObservation(_) => "failed-observation",
                _ => "delivery-id-discontinuity",
            };
            let shown = |id: Option<u64>| id.map_or("unknown".into(), |id| id.to_string());
            let facts = format!(
                "frame {} after {}, {}",
                shown(fault.frame_id),
                shown(fault.previous_frame_id),
                fault.status
            );
            described(kind, vec![fault.camera_id.clone()], facts)
        }
        FaultEvidence::FrameTriggerCorrespondence(fault) => {
            let late = late_cameras(&fault.frame_intervals_ns, fault.frame_period_ns);
            let facts = late
                .iter()
                .map(|(camera, more)| format!("{camera} came {more} Frame Triggers later"));
            let facts = facts.collect::<Vec<_>>().join(", ");
            let cameras = late.into_iter().map(|(camera, _)| camera).collect();
            described("frame-trigger-correspondence", cameras, facts)
        }
        FaultEvidence::SkippedFrameTriggers(counts) => {
            let facts = format!(
                "camera {} delivered {} frames for {} Frame Triggers",
                counts.camera_id, counts.delivered_frames, counts.generated_frame_triggers
            );
            let cameras = vec![counts.camera_id.clone()];
            described("skipped-frame-triggers", cameras, facts)
        }
        FaultEvidence::AcquisitionError { error_type } => {
            described("acquisition-error", Vec::new(), error_type.to_string())
        }
        FaultEvidence::InvalidObservation {} => {
            described("invalid-observation", Vec::new(), String::new())
        }
        FaultEvidence::MissingGroupMember { expected, observed } => {
            let missing = expected.iter().filter(|camera| !observed.contains(camera));
            let missing: Vec<_> = missing.cloned().collect();
            let facts = format!("no frame of {}", missing.join(", "));
            described("missing-group-member", missing, facts)
        }
        FaultEvidence::Other { kind, facts } => {
            let camera = facts.get("camera_id").and_then(|camera| camera.as_str());
            let cameras = camera.map(str::to_owned).into_iter().collect();
            described(kind, cameras, String::new())
        }
    }
}
