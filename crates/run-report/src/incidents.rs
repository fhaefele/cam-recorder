//! What went wrong during a session, as far as its log tells.

use crate::{
    faults::late_cameras,
    harmless::Meaning,
    history::MAX_ID_BYTES,
    problems::{plural, shortened},
    tally::Tally,
    timing::Irregularity,
};
use cam_recorder_events::{
    EventBody, Fault, FaultEvidence, FrameLoss, HostNanos, LINK_ERROR_RISE_PREFIX, Record,
};
use std::{
    collections::{BTreeMap, HashMap},
    hash::{DefaultHasher, Hash, Hasher},
    num::NonZeroU64,
};

/// Each kind of event and of fault has its own limit for each camera, so that a
/// long list of one cannot displace another one.
const MAX_OF_GROUP: usize = 32;
/// Groups of their own for a camera. A damaged log can name ever more cameras,
/// which then share the group without a camera.
const MAX_CAMERA_GROUPS: usize = 64;
/// Conditions that are remembered to recognise a repeated one, besides those in
/// the list.
const MAX_KNOWN: usize = 4096;

/// Kinds of faults that this version does not know, in [`Omitted::kind`].
pub(crate) const UNKNOWN_KIND: &str = "unknown";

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

/// Problems of one kind that were left out of the list because it has enough of
/// them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Omitted {
    /// The name of the event.
    pub event: &'static str,
    /// The kind of an integrity fault. Kinds that this version does not know
    /// are together under `unknown`.
    pub kind: Option<String>,
    pub cameras: Vec<String>,
    pub count: u64,
    /// There were too many to recognise a repeated one, so there can be fewer
    /// than `count`.
    pub can_be_fewer: bool,
    /// The last line that tells of one of them.
    pub last_line: u64,
    pub last_time: HostNanos,
}

/// The problems of a session, and how many there were for each camera.
#[derive(Clone, Debug, Default)]
pub struct Incidents {
    kept: Vec<Incident>,
    groups: Vec<Group>,
    group_of: HashMap<Kind, usize>,
    /// Where a condition is told, by its hash.
    known: HashMap<u64, Place>,
    /// The same for the irregular frames of a camera in an acquisition.
    irregular: HashMap<u64, Irregular>,
    by_camera: BTreeMap<String, Tally>,
    cameras_omitted: bool,
    serious: bool,
}

/// The event, the kind of a fault and the cameras.
type Kind = (&'static str, Option<String>, Vec<String>);

/// The problems with the same event, kind of fault and cameras.
#[derive(Clone, Debug)]
struct Group {
    kept: usize,
    /// With a count of zero as long as there is room.
    omitted: Omitted,
}

/// Where a problem is told.
#[derive(Clone, Copy, Debug)]
enum Place {
    /// Its index in the list.
    Kept(usize),
    /// The index of the group that counts it.
    Omitted(usize),
}

#[derive(Clone, Debug)]
struct Irregular {
    place: Place,
    first: Irregularity,
    last: Irregularity,
}

impl Incidents {
    /// In the order of their first lines.
    pub fn iter(&self) -> std::slice::Iter<'_, Incident> {
        self.kept.iter()
    }

    /// What is not in [`iter`](Self::iter).
    pub fn omitted(&self) -> impl Iterator<Item = &Omitted> {
        let omitted = self.groups.iter().map(|group| &group.omitted);
        omitted.filter(|omitted| omitted.count > 0)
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
        for (camera, counter, count) in link_errors(body) {
            let camera = shortened_id(camera);
            let errors = plural(count, "link error", "link errors");
            let description = format!("camera {camera} counted {errors} ({counter})");
            self.add(Incident {
                cameras: vec![camera],
                ..Incident::new(line, record, body, description)
            });
        }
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

    pub(crate) fn fault(
        &mut self,
        line: u64,
        record: &Record,
        body: &EventBody,
        fault: &Fault,
        described: Described,
    ) {
        self.serious = true;
        let Described {
            kind,
            cameras,
            facts,
        } = described;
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
        let key = hash(&(record.acquisition_index, camera));
        if let Some(known) = self.irregular.get_mut(&key)
            && !now.is_news_after(&known.first)
        {
            known.last = known.last.with(&now);
            let place = known.place;
            let description = known.first.describe(&known.last, camera);
            self.repeat(place, line, record.monotonic_ns);
            if let Place::Kept(index) = place {
                self.kept[index].description = shortened(description);
            }
            return;
        }
        let place = self.keep(Incident {
            cameras: vec![camera.to_owned()],
            ..Incident::new(line, record, body, now.describe(&now, camera))
        });
        if self.irregular.contains_key(&key) || self.can_remember(place, self.irregular.len()) {
            let entry = Irregular {
                place,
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
        if let Some(&place) = self.known.get(&condition) {
            return self.repeat(place, incident.line, incident.time);
        }
        let place = self.keep(incident);
        if self.can_remember(place, self.known.len()) {
            self.known.insert(condition, place);
        }
    }

    /// There is always room for what is in the list, because that is limited.
    fn can_remember(&mut self, place: Place, known: usize) -> bool {
        let Place::Omitted(group) = place else {
            return true;
        };
        let has_room = known < MAX_KNOWN;
        self.groups[group].omitted.can_be_fewer |= !has_room;
        has_room
    }

    fn repeat(&mut self, place: Place, line: u64, time: HostNanos) {
        match place {
            Place::Kept(index) => {
                let incident = &mut self.kept[index];
                incident.count += 1;
                (incident.last_line, incident.last_time) = (line, time);
            }
            Place::Omitted(group) => {
                let omitted = &mut self.groups[group].omitted;
                (omitted.last_line, omitted.last_time) = (line, time);
            }
        }
    }

    fn keep(&mut self, incident: Incident) -> Place {
        let incident = incident.shortened();
        let index = self.group(&incident);
        let group = &mut self.groups[index];
        if group.kept < MAX_OF_GROUP {
            group.kept += 1;
            self.kept.push(incident);
            return Place::Kept(self.kept.len() - 1);
        }
        group.omitted.count += 1;
        let place = Place::Omitted(index);
        self.repeat(place, incident.line, incident.time);
        place
    }

    /// The index of the group that an incident belongs to.
    fn group(&mut self, incident: &Incident) -> usize {
        let kind = incident.kind.as_deref();
        let kind = kind.map(|kind| {
            if KINDS.contains(&kind) {
                kind
            } else {
                UNKNOWN_KIND
            }
        });
        let mut key = (
            incident.event,
            kind.map(str::to_owned),
            incident.cameras.clone(),
        );
        if !self.group_of.contains_key(&key) && self.group_of.len() >= MAX_CAMERA_GROUPS {
            key.2.clear();
        }
        if let Some(&index) = self.group_of.get(&key) {
            return index;
        }
        let (event, kind, cameras) = key.clone();
        self.groups.push(Group {
            kept: 0,
            omitted: Omitted {
                event,
                kind,
                cameras,
                count: 0,
                can_be_fewer: false,
                last_line: incident.line,
                last_time: incident.time,
            },
        });
        self.group_of.insert(key, self.groups.len() - 1);
        self.groups.len() - 1
    }
}

/// Only rises on the camera side of the link. A raw total can be years old.
fn link_errors(body: &EventBody) -> impl Iterator<Item = (&str, &str, u64)> {
    let cameras = match body {
        EventBody::AcquisitionStopped(event) => event.transport_counters.as_ref(),
        _ => None,
    };
    cameras.into_iter().flatten().flat_map(|(camera, values)| {
        values
            .raw_diagnostics
            .iter()
            .filter_map(move |(key, rise)| {
                let counter = key.strip_prefix(LINK_ERROR_RISE_PREFIX)?;
                let count = u64::try_from((*rise)?).ok()?;
                (count > 0 && !counter.is_empty()).then_some((camera.as_str(), counter, count))
            })
    })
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
        let about = (&self.kind, &self.cameras, &self.recording);
        hash(&(self.acquisition, self.event, about, &self.description))
    }

    fn shortened(self) -> Self {
        let cameras = self.cameras.iter().take(16);
        Self {
            kind: self.kind.map(shortened),
            cameras: cameras.map(|camera| shortened_id(camera)).collect(),
            recording: self.recording.map(shortened),
            description: shortened(self.description),
            ..self
        }
    }
}

fn hash(value: &impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

/// Many problems are kept, and each can name many cameras. A copy, because the
/// original would keep all its memory.
fn shortened_id(camera: &str) -> String {
    if camera.len() <= MAX_ID_BYTES {
        return camera.to_owned();
    }
    let end = camera.floor_char_boundary(MAX_ID_BYTES - '…'.len_utf8());
    [&camera[..end], "…"].concat()
}

/// The kinds of faults that [`Described::of`] knows.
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

/// A fault in words.
pub(crate) struct Described {
    kind: String,
    /// The cameras that caused it, if it tells.
    pub(crate) cameras: Vec<String>,
    facts: Option<String>,
}

impl Described {
    pub(crate) fn of(evidence: &FaultEvidence) -> Self {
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
            FaultEvidence::FailedObservation(fault)
            | FaultEvidence::DeliveryIdDiscontinuity(fault) => {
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
}
