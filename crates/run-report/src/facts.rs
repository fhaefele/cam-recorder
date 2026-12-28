//! What a recording says about itself, shortened to what is compared.

use crate::{
    Excerpt,
    acknowledgement::StoredAcknowledgement,
    directory::{is_same, state_of},
    logged_settings::SettingsHash,
    problems::shortened,
};
use cam_recorder_recording::{
    Attributes, CompletionState, Contents, FileState, OpenProblem, Recording, Value,
    layout::EVIDENCE_BYTES_PER_IMAGE,
};
use std::path::Path;

/// Whether a file with the name of a recording is one.
#[derive(Clone, Debug, PartialEq)]
pub enum Condition {
    /// Everything but the images was read. It can still be damaged.
    Read(Box<Facts>),
    /// Damaged, or no recording at all.
    Damaged(String),
    /// From a recorder version that this program does not read. The text names
    /// the version.
    Unsupported(String),
    /// The system did not let it be read, or it is no regular file.
    Unreadable(String),
    /// It was removed, renamed or replaced while the report was made.
    Vanished,
    /// The report had no room left for it.
    NotInspected,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Facts {
    /// The recorder verified the file and gave it its final name.
    pub published: bool,
    /// The words `complete`, `incomplete` or `verification_failed`.
    pub completion_state: Option<Excerpt>,
    pub capture_complete: Option<bool>,
    /// What the file says. It can contradict the log.
    pub valid: Option<bool>,
    pub failure_cause: Option<Excerpt>,
    /// The path that was reserved for the recording.
    pub event_id: Option<Excerpt>,
    pub configuration_revision: Option<i128>,
    pub configuration_sha256: Option<Excerpt>,
    pub requested_configuration_sha256: Option<Excerpt>,
    pub frame_rate_hz: Option<f64>,
    pub window: Option<(u64, u64)>,
    pub cameras: Vec<StoredCamera>,
    /// The file has all cameras of its configuration and no others.
    pub camera_list_complete: bool,
    /// The first one of [`error_count`](Self::error_count).
    pub first_error: Option<String>,
    pub error_count: u64,
    pub warning_count: u64,
    /// All settings that were applied, and those that were asked for.
    pub(crate) settings: [Option<SettingsHash>; 2],
    pub(crate) output_filename: Option<Excerpt>,
    pub(crate) decision: Option<Excerpt>,
    pub(crate) request_source: Option<Excerpt>,
    pub(crate) configured_input: Option<Excerpt>,
    pub(crate) detected_ns: Option<i128>,
    pub(crate) decided_ns: Option<i128>,
    pub(crate) committed_ns: Option<i128>,
    pub(crate) last_received_ns: Option<u64>,
    pub(crate) acknowledgement: StoredAcknowledgement,
    /// Of all images with their evidence, as the writer counts them.
    pub(crate) uncompressed_bytes: Option<u128>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredCamera {
    /// The serial number.
    pub hardware_id: Option<String>,
    pub images: Option<u64>,
}

impl Condition {
    pub(crate) fn of(path: &Path, listed: &FileState) -> Self {
        let error = match Recording::open_no_link(path) {
            Ok(recording) if is_same(&recording.file_state(), listed) => {
                return Self::Read(Box::new(Facts::of(&recording)));
            }
            Ok(_) => return Self::Vanished,
            Err(error) => error,
        };
        match state_of(path, listed) {
            None => return Self::Vanished,
            // Nobody knows whether it is damaged.
            Some(now) if now != *listed => return Self::Unreadable(shortened(error.to_string())),
            Some(_) => {}
        }
        match &error.problem {
            OpenProblem::File(_) => Self::Unreadable(shortened(error.to_string())),
            OpenProblem::Unreadable(_) => Self::Damaged(shortened(error.to_string())),
            OpenProblem::UnsupportedLayout(_) => Self::Unsupported(shortened(error.to_string())),
        }
    }

    pub fn facts(&self) -> Option<&Facts> {
        match self {
            Self::Read(facts) => Some(facts),
            _ => None,
        }
    }

    /// Why nothing that the file says can be trusted.
    pub(crate) fn problem(&self) -> Option<String> {
        Some(match self {
            Self::Read(facts) => return facts.problem(),
            Self::Damaged(problem) | Self::Unsupported(problem) | Self::Unreadable(problem) => {
                problem.clone()
            }
            Self::Vanished => {
                "it was removed, renamed or replaced while the report was made".into()
            }
            Self::NotInspected => "the report has no room for more recordings".into(),
        })
    }

    pub(crate) fn held_bytes(&self) -> usize {
        let texts = match self {
            Self::Read(facts) => facts.held_bytes(),
            Self::Damaged(text) | Self::Unsupported(text) | Self::Unreadable(text) => text.len(),
            Self::Vanished | Self::NotInspected => 0,
        };
        size_of::<Self>() + texts
    }
}

/// Nothing if a number is not known. In a damaged file it can be anything.
fn sum_of_images(cameras: &[StoredCamera]) -> Option<u64> {
    let mut images = cameras.iter().map(|camera| camera.images);
    images.try_fold(0_u64, |sum, images| sum.checked_add(images?))
}

fn uncompressed_bytes(contents: &Contents) -> Option<u128> {
    let mut cameras = contents.cameras.iter();
    cameras.try_fold(0_u128, |sum, camera| {
        let images = camera.stored_images.as_ref()?;
        let evidence = u128::from(images.count) * u128::from(EVIDENCE_BYTES_PER_IMAGE);
        sum.checked_add(images.bytes?)?.checked_add(evidence)
    })
}

impl Facts {
    fn of(recording: &Recording) -> Self {
        let contents = recording.contents();
        let about = &contents.recording;
        let settings = &contents.configuration.attributes;
        let nothing = Attributes::default();
        let trigger = contents.trigger.as_ref();
        let trigger = trigger.map_or(&nothing, |trigger| &trigger.attributes);
        let text = |attributes: &Attributes, name| attributes.text(name).map(Excerpt::new);
        // The recorder reports the first loss of an invalid recording.
        let has_text = |cause: &&str| !cause.is_empty();
        let first_loss = || contents.losses.as_ref()?.first().map(String::as_str);
        let cause = about.text("failure_cause").filter(has_text);
        let findings = recording.findings();
        Self {
            published: recording.is_published(),
            completion_state: text(about, "completion_state"),
            capture_complete: contents.capture_complete(),
            valid: contents.valid(),
            failure_cause: cause.or_else(first_loss).map(Excerpt::new),
            event_id: text(trigger, "event_id").filter(|id| !id.as_str().is_empty()),
            configuration_revision: settings.integer("configuration_revision"),
            configuration_sha256: text(settings, "configuration_sha256"),
            requested_configuration_sha256: text(settings, "requested_configuration_sha256"),
            frame_rate_hz: contents.configuration.frame_rate(),
            window: contents
                .configuration
                .window()
                .map(|window| (window.pre, window.post)),
            cameras: contents
                .cameras
                .iter()
                .map(|camera| StoredCamera {
                    hardware_id: camera.hardware_id.clone(),
                    images: camera.stored_images.as_ref().map(|images| images.count),
                })
                .collect(),
            camera_list_complete: contents.camera_list_complete,
            first_error: findings.errors().next().map(ToString::to_string),
            error_count: findings.errors().count() as u64 + findings.omitted_errors(),
            warning_count: findings.notes().count() as u64 + findings.omitted_notes(),
            settings: [
                &contents.configuration.applied,
                &contents.configuration.requested,
            ]
            .map(|settings| settings.object().map(SettingsHash::of)),
            output_filename: match settings.get("output_filename") {
                Some(Value::Text(name)) if !name.is_empty() => Some(Excerpt::new(name)),
                _ => None,
            },
            decision: text(trigger, "decision"),
            request_source: text(trigger, "request_source"),
            configured_input: text(trigger, "configured_input"),
            detected_ns: trigger.integer("request_detected_ns"),
            decided_ns: trigger.integer("decision_timestamp_ns"),
            committed_ns: trigger.integer("boundary_committed_ns"),
            last_received_ns: contents.last_received_ns(),
            acknowledgement: StoredAcknowledgement::of(trigger),
            uncompressed_bytes: uncompressed_bytes(contents),
        }
    }

    pub(crate) fn is_state(&self, state: CompletionState) -> bool {
        let word = match state {
            CompletionState::Complete => "complete",
            CompletionState::Incomplete => "incomplete",
            CompletionState::VerificationFailed => "verification_failed",
        };
        let found = self.completion_state.as_ref();
        found.is_some_and(|found| found.as_str() == word)
    }

    pub(crate) fn problem(&self) -> Option<String> {
        let first = self.first_error.as_ref()?;
        Some(match self.error_count {
            1 => first.clone(),
            count => format!("{first} (and {} more errors)", count - 1),
        })
    }

    /// All images, or nothing if the number for one camera is unknown.
    pub fn stored_frames(&self) -> Option<u64> {
        sum_of_images(&self.cameras).filter(|_| self.camera_list_complete)
    }

    fn held_bytes(&self) -> usize {
        let texts = [
            &self.completion_state,
            &self.failure_cause,
            &self.event_id,
            &self.configuration_sha256,
            &self.requested_configuration_sha256,
            &self.output_filename,
            &self.decision,
            &self.request_source,
            &self.configured_input,
        ];
        let texts = texts.into_iter().flatten().map(Excerpt::held_bytes);
        let cameras = self.cameras.iter().map(|camera| {
            size_of::<StoredCamera>() + camera.hardware_id.as_ref().map_or(0, String::len)
        });
        let error = self.first_error.as_ref().map_or(0, String::len);
        let texts = texts.sum::<usize>() + self.acknowledgement.held_bytes();
        size_of::<Self>() + texts + cameras.sum::<usize>() + error
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn impossible_numbers_of_images_are_no_sum() {
        let camera = |images| StoredCamera {
            hardware_id: None,
            images,
        };
        let sum = |counts: &[Option<u64>]| {
            let cameras: Vec<_> = counts.iter().copied().map(camera).collect();
            sum_of_images(&cameras)
        };
        assert_eq!(sum(&[Some(5), Some(4)]), Some(9));
        assert_eq!(sum(&[Some(5), None]), None);
        assert_eq!(sum(&[Some(u64::MAX), Some(1)]), None);
    }
}
