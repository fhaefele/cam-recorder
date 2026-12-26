//! What went wrong during a session, as far as its log tells.

use crate::{
    faults::{Place, late_cameras},
    harmless::Meaning,
    problems::{plural, shortened},
    tally::Tally,
    timing::Irregularity,
};
use cam_recorder_events::{EventBody, Fault, FaultEvidence, FrameLoss, HostNanos, Record};
use std::{
    collections::{BTreeMap, HashMap},
    hash::{DefaultHasher, Hash, Hasher},
    num::NonZeroU64,
};

/// Each kind of event and of fault has its own limit, so that a long list of one
/// kind cannot displace another one.
const MAX_OF_KIND: usize = 32;
/// Conditions that are remembered to recognise a repeated one.
const MAX_KNOWN: usize = 4096;

/// A problem that one or more events tell of in the same way.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Incident {
    /// The first line, counted from 1.
    pub line: u64,
    pub time: HostNanos,
    pub last_line: u64,
    pub last_time: HostNanos,
    /// How many lines tell of it.
    pub count: u64,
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

/// The problems of a session, and how many there were for each camera.
#[derive(Clone, Debug, Default)]
pub struct Incidents {
    kept: Vec<Incident>,
    kept_of_kind: BTreeMap<String, usize>,
    omitted: Tally,
    /// Where a condition is in `kept`, by its hash. Nothing if it was left out.
    known: HashMap<u64, Option<usize>>,
    /// The same for the irregular frames of a camera.
    irregular: HashMap<(NonZeroU64, String), Irregular>,
    by_camera: BTreeMap<String, Tally>,
    cameras_omitted: bool,
    serious: bool,
}

#[derive(Clone, Debug)]
struct Irregular {
    index: Option<usize>,
    first: Irregularity,
    last: Irregularity,
}

impl Incidents {
    /// In the order of their first lines.
    pub fn iter(&self) -> std::slice::Iter<'_, Incident> {
        self.kept.iter()
    }

    /// How many are not in [`iter`](Self::iter), by the event and the kind of
    /// fault.
    pub fn omitted(&self) -> &Tally {
        &self.omitted
    }

    /// The kinds of integrity faults and lost frames by serial number.
    pub fn by_camera(&self) -> impl Iterator<Item = (&str, &Tally)> {
        self.by_camera
            .iter()
            .map(|(camera, kinds)| (camera.as_str(), kinds))
    }

    /// Whether anything happened that is not known to be harmless.
    pub(crate) fn are_serious(&self) -> bool {
        self.serious
    }

    pub(crate) fn has_too_many_cameras(&self) -> bool {
        self.cameras_omitted
    }

    pub(crate) fn observe(
        &mut self,
        line: u64,
        record: &Record,
        body: &EventBody,
        meaning: Meaning,
    ) {
        let description = match meaning {
            Meaning::Harmless => return,
            Meaning::Shown(description) => description,
            Meaning::Trouble(description) => {
                self.serious = true;
                description
            }
        };
        if let EventBody::CameraTiming(event) = body {
            for (camera, timing) in &event.cameras {
                if let Some(irregularity) = Irregularity::of(timing) {
                    self.irregular_frames(line, record, body, camera, irregularity);
                }
            }
            return;
        }
        let mut incident = Incident::new(line, record, body, description);
        if let EventBody::FrameLoss(FrameLoss::Observed(loss)) = body {
            self.count(&loss.camera_id, "frame-loss");
            incident.cameras = vec![loss.camera_id.clone()];
        }
        self.add(incident);
    }

    /// A fault that only repeats what an earlier line said is not shown again.
    pub(crate) fn fault(
        &mut self,
        line: u64,
        record: &Record,
        body: &EventBody,
        (fault, place, is_new): (&Fault, Place, bool),
    ) {
        self.serious = true;
        if !is_new && place != Place::Here {
            return;
        }
        let Described {
            kind,
            cameras,
            facts,
        } = describe(&fault.evidence);
        for camera in &cameras {
            self.count(camera, &kind);
        }
        let description = match facts {
            Some(facts) => format!("{} ({facts})", fault.reason),
            None => fault.reason.clone(),
        };
        self.add(Incident {
            kind: Some(kind),
            cameras,
            ..Incident::new(line, record, body, description)
        });
    }

    fn irregular_frames(
        &mut self,
        line: u64,
        record: &Record,
        body: &EventBody,
        camera: &str,
        now: Irregularity,
    ) {
        let key = (record.acquisition_index, camera.to_owned());
        if let Some(known) = self.irregular.get_mut(&key)
            && !now.is_news_after(&known.first)
        {
            known.last = known.last.with(&now);
            if let Some(index) = known.index {
                self.kept[index].repeat(line, record.monotonic_ns);
                let description = known.first.describe(&known.last, camera);
                self.kept[index].description = shortened(description);
            }
            return;
        }
        let index = self.keep(Incident {
            cameras: vec![camera.to_owned()],
            ..Incident::new(line, record, body, now.describe(&now, camera))
        });
        let has_room = self.irregular.len() < MAX_KNOWN && camera.len() <= 512;
        if has_room || self.irregular.contains_key(&key) {
            let entry = Irregular {
                index,
                first: now,
                last: now,
            };
            self.irregular.insert(key, entry);
        }
    }

    fn count(&mut self, camera: &str, kind: &str) {
        let has_room = self.by_camera.len() < 64 && camera.len() <= 512;
        if has_room || self.by_camera.contains_key(camera) {
            self.by_camera.entry(camera.into()).or_default().add(kind);
        } else {
            self.cameras_omitted = true;
        }
    }

    fn add(&mut self, incident: Incident) {
        let condition = incident.condition();
        match self.known.get(&condition) {
            Some(Some(index)) => self.kept[*index].repeat(incident.line, incident.time),
            Some(None) => {}
            None => {
                let index = self.keep(incident);
                if self.known.len() < MAX_KNOWN {
                    self.known.insert(condition, index);
                }
            }
        }
    }

    /// Returns where it is, or nothing if it was left out.
    fn keep(&mut self, incident: Incident) -> Option<usize> {
        let kind = match incident.kind.as_deref() {
            None => incident.event.to_owned(),
            Some(kind) if KINDS.contains(&kind) => format!("{} {kind}", incident.event),
            Some(_) => format!("{} of an unknown kind", incident.event),
        };
        let kept = self.kept_of_kind.entry(kind.clone()).or_default();
        if *kept == MAX_OF_KIND {
            self.omitted.add(&kind);
            return None;
        }
        *kept += 1;
        self.kept.push(incident.shortened());
        Some(self.kept.len() - 1)
    }
}

impl Incident {
    fn new(line: u64, record: &Record, body: &EventBody, description: String) -> Self {
        let recording = body.segment();
        Self {
            line,
            time: record.monotonic_ns,
            last_line: line,
            last_time: record.monotonic_ns,
            count: 1,
            acquisition: record.acquisition_index,
            event: body.name(),
            kind: None,
            cameras: Vec::new(),
            recording: recording.map(|segment| segment.event_id.to_string()),
            description,
        }
    }

    /// The same for two events that say the same.
    fn condition(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        let about = (&self.kind, &self.cameras, &self.recording);
        (self.acquisition, self.event, about, &self.description).hash(&mut hasher);
        hasher.finish()
    }

    fn repeat(&mut self, line: u64, time: HostNanos) {
        self.count += 1;
        self.last_line = line;
        self.last_time = time;
    }

    fn shortened(self) -> Self {
        Self {
            kind: self.kind.map(shortened),
            cameras: self.cameras.into_iter().take(16).map(shortened).collect(),
            recording: self.recording.map(shortened),
            description: shortened(self.description),
            ..self
        }
    }
}

/// The kinds of faults that [`describe`] knows.
const KINDS: [&str; 8] = [
    "transport",
    "failed-observation",
    "delivery-id-discontinuity",
    "frame-trigger-correspondence",
    "skipped-frame-triggers",
    "acquisition-error",
    "invalid-observation",
    "missing-group-member",
];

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
            let facts = late.iter().map(|(camera, more)| {
                format!(
                    "{camera} came {} late",
                    plural(*more, "Frame Trigger", "Frame Triggers")
                )
            });
            let facts = facts.collect::<Vec<_>>().join(", ");
            let cameras = late.into_iter().map(|(camera, _)| camera).collect();
            described("frame-trigger-correspondence", cameras, facts)
        }
        FaultEvidence::SkippedFrameTriggers(counts) => {
            let facts = format!(
                "camera {} delivered {} for {}",
                counts.camera_id,
                plural(counts.delivered_frames, "frame", "frames"),
                plural(
                    counts.generated_frame_triggers,
                    "Frame Trigger",
                    "Frame Triggers"
                )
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
