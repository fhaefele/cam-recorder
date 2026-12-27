//! The settings and cameras of a session as its log tells them.

use cam_recorder_events::{CameraTimings, ConfigurationApplied, EventBody, Startup};
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    hash::{DefaultHasher, Hash, Hasher},
};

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
    /// Hashes of all settings, only to compare them within one program.
    applied: Option<u64>,
    requested: Option<u64>,
}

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

fn hash(settings: &Map<String, Value>) -> u64 {
    let mut hasher = DefaultHasher::new();
    settings.hash(&mut hasher);
    hasher.finish()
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
            requested: Some(hash(&startup.requested_configuration)),
        }
    }

    fn of_applied(applied: &ConfigurationApplied) -> Self {
        Self {
            sha256: Some(applied.configuration_sha256.clone()),
            requested: Some(hash(&applied.requested_configuration)),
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
            applied: Some(hash(settings)),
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

    /// Whether the log has other settings than these for the revision.
    pub(crate) fn is_other_than(&self, settings: &Map<String, Value>) -> bool {
        self.applied
            .is_some_and(|applied| applied != hash(settings))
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
            EventBody::Startup(startup) => {
                let count = agrees(&mut self.camera_count, Some(startup.camera_count));
                let told = SettingsRevision::of_startup(startup);
                self.take(revision, told, &startup.resolved_configuration) && count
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
            _ => true,
        }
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
        let Some(rate) = self.revision(revision).and_then(|one| one.frame_rate_hz) else {
            return true;
        };
        let told = timings.values().filter_map(|one| one.configured_rate_hz);
        told.into_iter().all(|told| told == rate)
    }

    fn is_the_pre_trigger_window(&self, revision: u64, frames: u64) -> bool {
        let known = self
            .revision(revision)
            .and_then(|one| one.pre_trigger_frames);
        known.is_none_or(|known| known == frames)
    }
}
