//! What went wrong during a session, as far as its log tells.

use crate::{
    faults::{Place, late_cameras},
    harmless::Meaning,
    problems::shortened,
    tally::Tally,
};
use cam_recorder_events::{EventBody, Fault, FaultEvidence, FrameLoss, Record};
use std::{collections::BTreeMap, num::NonZeroU64};

const MAX_KEPT: usize = 64;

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
        let mut incident = Incident::new(line, record, body, description);
        if let EventBody::FrameLoss(FrameLoss::Observed(loss)) = body {
            self.count(&loss.camera_id, "frame-loss");
            incident.cameras = vec![shortened(loss.camera_id.clone())];
        }
        self.keep(incident);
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
        self.keep(Incident {
            kind: Some(shortened(kind)),
            cameras: cameras.into_iter().take(16).map(shortened).collect(),
            ..Incident::new(line, record, body, description)
        });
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
