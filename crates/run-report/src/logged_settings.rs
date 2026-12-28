//! The settings and cameras of a session as its log tells them.

use cam_recorder_events::{
    CameraTimings, Capacity, ConfigurationApplied, Decision, EventBody, FaultEvidence, Startup,
};
use cam_recorder_timing::{FrameRate, PulseRun};
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    hash::{DefaultHasher, Hash, Hasher},
};

/// The keys of the facts that a line has for each camera.
const BY_CAMERA: [&str; 15] = [
    "camera_timing",
    "cameras",
    "frame_counts",
    "frame_id_sources",
    "frame_ids",
    "frame_ids_after",
    "frame_ids_before",
    "frame_intervals_ns",
    "frame_timestamps_ns",
    "observed_counts",
    "ready_frame_counts",
    "transport_counters",
    "transport_counters_after",
    "transport_counters_before",
    "unavailable",
];

/// What a checked correspondence fault tells us about each named camera.
#[derive(Clone, Copy, Default)]
pub(crate) struct Corroboration<'a> {
    pub cameras: &'a [String],
    pub minimum_frames: u64,
}

/// What a log says about the settings of its session and the cameras in them.
///
/// The recorder writes most of it several times. One rule holds for all: a fact
/// must have the same value everywhere, and a line that leaves it out says
/// nothing about it. Tuning makes a new revision with values of its own.
///
/// The reader of the log already compares what a whole capture depends on: the
/// cameras, the window and the revision that a line may have.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct LoggedSettings {
    cameras: Option<BTreeSet<String>>,
    revisions: BTreeMap<u64, SettingsRevision>,
    /// Only legacy sessions can reset the counters without changing acquisition.
    implicit_restarts: bool,
    explicit_restarts: bool,
    /// Full-sensor preview uses its own rate but creates no settings revision.
    preview_rate_hz: Option<f64>,
    held_bytes: usize,
}

/// The settings with one revision number. Each value is the one that the log
/// tells first.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct SettingsRevision {
    pub(crate) sha256: Option<String>,
    pub(crate) requested_sha256: Option<String>,
    pub(crate) frame_rate_hz: Option<f64>,
    pub(crate) pre_trigger_frames: Option<u64>,
    pub(crate) post_trigger_frames: Option<u64>,
    recording_capacity: Option<u64>,
    pub(crate) applied: Option<SettingsHash>,
    pub(crate) requested: Option<SettingsHash>,
}

/// Stands for all settings together. It only serves to compare them within one
/// program.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SettingsHash(u64);

/// Keeps the first value and tells whether another one is the same.
fn agrees<T: PartialEq>(known: &mut Option<T>, told: Option<T>) -> bool {
    match (&*known, told) {
        (_, None) => true,
        (Some(known), Some(told)) => *known == told,
        (None, told) => {
            *known = told;
            true
        }
    }
}

impl SettingsHash {
    pub(crate) fn of(settings: &Map<String, Value>) -> Self {
        let mut hasher = DefaultHasher::new();
        settings.hash(&mut hasher);
        Self(hasher.finish())
    }

    /// Nothing if the text is no JSON object.
    pub(crate) fn of_json(settings: &str) -> Option<Self> {
        serde_json::from_str(settings)
            .ok()
            .map(|settings| Self::of(&settings))
    }
}

impl SettingsRevision {
    fn of_startup(startup: &Startup) -> Self {
        Self {
            sha256: Some(startup.configuration_sha256.clone()),
            requested_sha256: Some(startup.requested_configuration_sha256.clone()),
            frame_rate_hz: startup.frame_rate_hz,
            recording_capacity: Some(startup.capacity.recording_capacity.get()),
            requested: Some(SettingsHash::of(&startup.requested_configuration)),
            ..Self::default()
        }
    }

    fn of_applied(applied: &ConfigurationApplied) -> Self {
        Self {
            sha256: Some(applied.configuration_sha256.clone()),
            requested: Some(SettingsHash::of(&applied.requested_configuration)),
            ..Self::default()
        }
    }

    fn of_settings(settings: &Map<String, Value>) -> Self {
        let value = |section: &str, key: &str| settings.get(section)?.get(key);
        let count = |key| value("recording", key)?.as_u64();
        Self {
            frame_rate_hz: value("hardware", "frame_rate_hz").and_then(Value::as_f64),
            pre_trigger_frames: count("pre_trigger_frames"),
            post_trigger_frames: count("post_trigger_frames"),
            recording_capacity: count("recording_capacity"),
            applied: Some(SettingsHash::of(settings)),
            ..Self::default()
        }
    }

    fn take(&mut self, told: Self) -> bool {
        let Self {
            sha256,
            requested_sha256,
            frame_rate_hz,
            pre_trigger_frames,
            post_trigger_frames,
            recording_capacity,
            applied,
            requested,
        } = told;
        [
            agrees(&mut self.sha256, sha256),
            agrees(&mut self.requested_sha256, requested_sha256),
            agrees(&mut self.frame_rate_hz, frame_rate_hz),
            agrees(&mut self.pre_trigger_frames, pre_trigger_frames),
            agrees(&mut self.post_trigger_frames, post_trigger_frames),
            agrees(&mut self.recording_capacity, recording_capacity),
            agrees(&mut self.applied, applied),
            agrees(&mut self.requested, requested),
        ]
        .iter()
        .all(|agrees| *agrees)
    }

    fn held_bytes(&self) -> usize {
        let texts = [&self.sha256, &self.requested_sha256];
        let texts = texts.into_iter().flatten().map(String::len);
        size_of::<(u64, Self)>() + texts.sum::<usize>()
    }
}

impl LoggedSettings {
    /// The serial numbers of the cameras.
    pub(crate) fn cameras(&self) -> Option<&BTreeSet<String>> {
        self.cameras.as_ref()
    }

    pub(crate) fn revision(&self, revision: u64) -> Option<&SettingsRevision> {
        self.revisions.get(&revision)
    }

    pub(crate) fn revisions(&self) -> impl Iterator<Item = (u64, &SettingsRevision)> {
        self.revisions
            .iter()
            .map(|(number, settings)| (*number, settings))
    }

    /// Takes what an event says about the settings with its revision number.
    /// Returns whether it agrees with the lines before it.
    pub(crate) fn observe(&mut self, revision: u64, body: &EventBody) -> bool {
        match body {
            EventBody::TuningUnlocked(event) => {
                self.explicit_restarts |= event.explicit_restarts;
                self.implicit_restarts = !self.explicit_restarts;
            }
            EventBody::TuningRestarting(_) => {
                self.explicit_restarts = true;
                self.implicit_restarts = false;
                self.preview_rate_hz = None;
            }
            EventBody::RecoveryRestarting(_) => self.preview_rate_hz = None,
            EventBody::TuningRoiContext(context) if self.explicit_restarts => {
                self.preview_rate_hz = context
                    .temporary_configuration
                    .get("hardware")
                    .and_then(|hardware| hardware.get("frame_rate_hz"))
                    .and_then(Value::as_f64);
            }
            EventBody::ConfigurationApplied(_) => self.implicit_restarts = !self.explicit_restarts,
            EventBody::TuningLocked(_) => self.implicit_restarts = false,
            // The line that tells the end can be missing.
            EventBody::Request(request) => {
                self.implicit_restarts &= matches!(request.decision, Decision::Rejected { .. });
            }
            _ => {}
        }
        match body {
            EventBody::Startup(startup) => {
                let told = SettingsRevision::of_startup(startup);
                let settings = &startup.resolved_configuration;
                self.take(revision, told, settings) && has_its_requests(startup)
            }
            EventBody::ConfigurationApplied(applied) => {
                let told = SettingsRevision::of_applied(applied);
                self.take(revision, told, &applied.resolved_configuration)
            }
            EventBody::CameraTiming(timing) => self.have_the_rate(revision, &timing.cameras),
            EventBody::AcquisitionStopped(stopped) => {
                self.have_the_rate(revision, &stopped.camera_timing)
            }
            EventBody::SegmentIncomplete(incomplete) => {
                self.have_the_rate(revision, &incomplete.camera_timing)
            }
            EventBody::IntegrityFault(event) => match &event.fault.evidence {
                FaultEvidence::FrameTriggerCorrespondence(fault) => {
                    self.has_the_period(revision, fault.frame_period_ns)
                }
                _ => true,
            },
            EventBody::Request(request) => self.is_the_capacity(revision, &request.capacity),
            EventBody::TuningLocked(locked) => self.is_the_capacity(revision, &locked.capacity),
            EventBody::CapacityReleased(released) => {
                self.is_the_capacity(revision, &released.capacity)
            }
            _ => true,
        }
    }

    /// Whether an event tells no text about a revision that is not known yet. The
    /// names of the cameras are only kept once.
    pub(crate) fn are_known(&self, revision: u64, body: &EventBody) -> bool {
        let tells_request = matches!(body, EventBody::Startup(_));
        self.revision(revision)
            .is_some_and(|known| !tells_request || known.requested_sha256.is_some())
    }

    pub(crate) fn may_have_restarted(&self) -> bool {
        self.implicit_restarts
    }

    /// A long interval alone can be a delayed transfer. Require the recorder's
    /// judgement and the corresponding observations for the known cameras and
    /// period. Older logs have the observations only.
    pub(crate) fn corroborated_skips<'a>(
        &self,
        revision: u64,
        evidence: &'a FaultEvidence,
        prior_frames: u64,
    ) -> Corroboration<'a> {
        let FaultEvidence::FrameTriggerCorrespondence(fault) = evidence else {
            return Corroboration::default();
        };
        let Some(rate) = self
            .rate(revision)
            .and_then(|hz| FrameRate::from_hz(hz).ok())
        else {
            return Corroboration::default();
        };
        let skips = &fault.corroborated_skips;
        let intervals = &fault.frame_intervals_ns;
        let period = i128::from(fault.frame_period_ns);
        if skips.is_empty()
            || skips.len() >= intervals.len()
            || intervals.len() > 4
            || period == 0
            || !self.has_the_period(revision, fault.frame_period_ns)
            || self
                .cameras()
                .is_none_or(|names| !names.iter().eq(intervals.keys()))
            || fault.frame_ids.len() != intervals.len()
            || fault.frame_timestamps_ns.len() != intervals.len()
        {
            return Corroboration::default();
        }
        // The first delivery can be numbered zero. The excluded settling
        // groups, earlier window and first doubtful group must all fit.
        let Some(minimum_frames) = PulseRun::settling_groups(rate)
            .checked_add(prior_frames)
            .and_then(|before| before.checked_add(1))
        else {
            return Corroboration::default();
        };
        let complete = intervals.iter().all(|(name, &interval)| {
            interval > 0
                && matches!(fault.frame_ids.get(name), Some(Some(id)) if *id >= minimum_frames - 1)
                && fault
                    .frame_timestamps_ns
                    .get(name)
                    .is_some_and(|time| time.0 > interval as u64)
        });
        let long = |ns: i64| 2 * i128::from(ns) >= 3 * period;
        let reference = intervals.values().any(|&ns| !long(ns));
        let consistent = skips.iter().enumerate().all(|(i, camera)| {
            !skips[..i].contains(camera) && intervals.get(camera).is_some_and(|&ns| long(ns))
        });
        if complete && reference && consistent {
            Corroboration {
                cameras: skips,
                minimum_frames,
            }
        } else {
            Corroboration::default()
        }
    }

    /// The first camera of a line that is not one of the session.
    pub(crate) fn stranger<'a>(&self, fields: &'a Map<String, Value>) -> Option<&'a str> {
        let known = self.cameras.as_ref()?;
        let mut names = Vec::new();
        cameras_of(fields, &mut names);
        names.into_iter().find(|name| !known.contains(*name))
    }

    /// About how much memory they need.
    pub(crate) fn held_bytes(&self) -> usize {
        let cameras = self.cameras.iter().flatten().map(String::len);
        self.held_bytes + cameras.sum::<usize>()
    }

    fn take(
        &mut self,
        revision: u64,
        told: SettingsRevision,
        settings: &Map<String, Value>,
    ) -> bool {
        let is_new = !self.revisions.contains_key(&revision);
        let known = self.revisions.entry(revision).or_default();
        let before = if is_new { 0 } else { known.held_bytes() };
        let agree = [
            known.take(told),
            known.take(SettingsRevision::of_settings(settings)),
        ];
        self.held_bytes += known.held_bytes() - before;
        if self.cameras.is_none() {
            let sections = settings.values();
            let cameras: BTreeSet<_> = sections
                .filter_map(|section| Some(section.get("hardware_id")?.as_str()?.to_owned()))
                .collect();
            self.cameras = Some(cameras).filter(|cameras| !cameras.is_empty());
        }
        agree == [true; 2]
    }

    /// Nothing while the cameras can have another rate that no line tells.
    fn rate(&self, revision: u64) -> Option<f64> {
        if self.implicit_restarts {
            return None;
        }
        self.preview_rate_hz
            .or_else(|| self.revision(revision)?.frame_rate_hz)
    }

    fn have_the_rate(&self, revision: u64, timings: &CameraTimings) -> bool {
        let rate = self.rate(revision);
        let mut told = timings.values().filter_map(|one| one.configured_rate_hz);
        rate.is_none_or(|rate| told.all(|told| told == rate))
    }

    /// The recorder calculates the time between two Frame Triggers from the rate
    /// that it read back. It rounds the time, and takes a rate for the requested
    /// one if the two differ by less than 0.1 ppm or 10 µHz.
    fn has_the_period(&self, revision: u64, told_ns: u64) -> bool {
        self.rate(revision).is_none_or(|rate| {
            let period_ns = 1e9 / rate;
            let tolerance = f64::max(1e-7, 1e-5 / rate);
            (told_ns as f64 - period_ns).abs() <= 1.0 + tolerance * period_ns
        })
    }

    fn is_the_capacity(&self, revision: u64, told: &Capacity) -> bool {
        let known = self
            .revision(revision)
            .and_then(|one| one.recording_capacity);
        known.is_none_or(|known| known == told.recording_capacity.get())
    }
}

/// Whether a start tells the same about requests and files as its settings.
fn has_its_requests(startup: &Startup) -> bool {
    let recording = startup.resolved_configuration.get("recording");
    let setting = |key| recording.and_then(|recording| recording.get(key));
    let is_disabled = setting("keyboard_enabled") == Some(&Value::Bool(false));
    let binding = setting("keyboard_binding").filter(|_| !is_disabled);
    let same = |setting: Option<&Value>, told: Value| setting.is_none_or(|one| *one == told);
    is_disabled == startup.keyboard_binding.is_none()
        && same(binding, startup.keyboard_binding.clone().into())
        && same(
            setting("front_gpio_enabled"),
            startup.front_gpio_enabled.into(),
        )
        && same(
            setting("filename"),
            startup.filename_template.clone().into(),
        )
}

/// Adds the names of the cameras that a line is about.
fn cameras_of<'a>(fields: &'a Map<String, Value>, names: &mut Vec<&'a str>) {
    for (key, value) in fields {
        match (&**key, value) {
            ("resolved_configuration" | "requested_configuration", _) => {}
            ("camera_id", Value::String(name)) => names.push(name),
            ("expected" | "observed" | "corroborated_skips", Value::Array(all)) => {
                names.extend(all.iter().filter_map(Value::as_str));
            }
            (key, Value::Object(cameras)) if BY_CAMERA.contains(&key) => {
                names.extend(cameras.keys().map(String::as_str));
            }
            (_, Value::Object(inner)) => cameras_of(inner, names),
            (_, Value::Array(all)) => {
                for inner in all.iter().filter_map(Value::as_object) {
                    cameras_of(inner, names);
                }
            }
            _ => {}
        }
    }
}
