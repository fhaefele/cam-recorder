//! The settings and cameras of a session as its log tells them.

use cam_recorder_events::{
    CameraTimings, Capacity, ConfigurationApplied, EventBody, Lifecycle, LifecycleState, Startup,
};
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    hash::{DefaultHasher, Hash, Hasher},
};

const MAX_UNTOLD: usize = 64;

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

/// What a log says about the settings of its session and the cameras in them.
///
/// The recorder writes most of it several times. One rule holds for all: a fact
/// must have the same value everywhere, and a line that leaves it out says
/// nothing about it. Tuning makes a new revision with values of its own.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct LoggedSettings {
    cameras: Option<BTreeSet<String>>,
    camera_count: Option<u64>,
    revisions: BTreeMap<u64, SettingsRevision>,
    /// Revisions that a line had before another one told their settings, with the
    /// number of that line.
    untold: BTreeMap<u64, u64>,
    /// The operator tunes the cameras. The recorder tries settings then that no
    /// line tells, and starts the cameras again without a line about it.
    is_tuning: bool,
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
            pre_trigger_frames: Some(startup.pre_trigger_frames),
            post_trigger_frames: Some(startup.post_trigger_frames),
            recording_capacity: Some(startup.capacity.recording_capacity.get()),
            applied: None,
            requested: Some(SettingsHash::of(&startup.requested_configuration)),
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

    /// As the log tells it first, with or without the serial numbers.
    pub(crate) fn camera_count(&self) -> Option<u64> {
        self.camera_count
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
            EventBody::Lifecycle(Lifecycle {
                state: LifecycleState::TuningDraining,
                ..
            })
            | EventBody::TuningUnlocked(_)
            | EventBody::ConfigurationApplied(_) => self.is_tuning = true,
            EventBody::TuningLocked(_) => self.is_tuning = false,
            _ => {}
        }
        match body {
            EventBody::Startup(startup) => {
                let count = agrees(&mut self.camera_count, Some(startup.camera_count));
                let told = SettingsRevision::of_startup(startup);
                let settings = &startup.resolved_configuration;
                self.take(revision, told, settings) && count && has_its_requests(startup)
            }
            EventBody::ConfigurationApplied(applied) => {
                let told = SettingsRevision::of_applied(applied);
                self.take(revision, told, &applied.resolved_configuration)
            }
            EventBody::HardwareConfiguration(hardware) => {
                self.are_the_cameras(hardware.camera_ids.iter().cloned().collect())
            }
            EventBody::CameraTiming(timing) => self.have_the_rate(revision, &timing.cameras),
            EventBody::AcquisitionStopped(stopped) => {
                self.have_the_rate(revision, &stopped.camera_timing)
            }
            EventBody::SegmentIncomplete(incomplete) => {
                self.have_the_rate(revision, &incomplete.camera_timing)
            }
            EventBody::RecoveryHistoryReady(ready) => {
                self.is_the_pre_trigger_window(revision, ready.pre_trigger_frames)
            }
            EventBody::RecoveryComplete(complete) => {
                self.is_the_pre_trigger_window(revision, complete.pre_trigger_frames)
            }
            EventBody::Request(request) => self.is_the_capacity(revision, &request.capacity),
            EventBody::TuningLocked(capacity) => self.is_the_capacity(revision, capacity),
            EventBody::CapacityReleased(released) => {
                self.is_the_capacity(revision, &released.capacity)
            }
            _ => true,
        }
    }

    pub(crate) fn is_tuning(&self) -> bool {
        self.is_tuning
    }

    /// Notes the revision of any line. While new settings are applied, a line of
    /// another thread can come just before the one that tells them.
    pub(crate) fn mention(&mut self, line: u64, revision: u64) {
        if !self.revisions.contains_key(&revision) && self.untold.len() < MAX_UNTOLD {
            self.untold.entry(revision).or_insert(line);
        }
    }

    /// The first line with a revision whose settings are nowhere in the log.
    pub(crate) fn never_told(&self) -> Option<(u64, u64)> {
        let mut untold = self.untold.iter();
        untold
            .find(|(revision, _)| !self.revisions.contains_key(revision))
            .map(|(&revision, &line)| (revision, line))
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
        let cameras: BTreeSet<_> = settings
            .values()
            .filter_map(|section| Some(section.get("hardware_id")?.as_str()?.to_owned()))
            .collect();
        let same_cameras = cameras.is_empty() || self.are_the_cameras(cameras);
        agree == [true; 2] && same_cameras
    }

    fn are_the_cameras(&mut self, cameras: BTreeSet<String>) -> bool {
        let count = agrees(&mut self.camera_count, Some(cameras.len() as u64));
        agrees(&mut self.cameras, Some(cameras)) && count
    }

    fn have_the_rate(&self, revision: u64, timings: &CameraTimings) -> bool {
        let known = self.revision(revision).filter(|_| !self.is_tuning);
        let Some(rate) = known.and_then(|one| one.frame_rate_hz) else {
            return true;
        };
        let told = timings.values().filter_map(|one| one.configured_rate_hz);
        told.into_iter().all(|told| told == rate)
    }

    fn is_the_capacity(&self, revision: u64, told: &Capacity) -> bool {
        let known = self
            .revision(revision)
            .and_then(|one| one.recording_capacity);
        known.is_none_or(|known| known == told.recording_capacity.get())
    }

    fn is_the_pre_trigger_window(&self, revision: u64, frames: u64) -> bool {
        let known = self
            .revision(revision)
            .and_then(|one| one.pre_trigger_frames);
        known.is_none_or(|known| known == frames)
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
            ("expected" | "observed", Value::Array(all)) => {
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
