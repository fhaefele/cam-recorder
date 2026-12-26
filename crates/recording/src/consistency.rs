//! The rules that connect the parts of a recording.

use crate::{
    contents::{Camera, Contents, StoredImages, Window},
    evidence::is_frame_loss,
    json::Object,
    loader::{DictionaryColumn, MAX_ROWS},
    value::Attributes,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// Slots that a file can have. A recorder uses the first four.
const MAX_CAMERAS: usize = 16;

pub(crate) const CXP_SOURCE_TAG: &str = "cxp-source-tag";
/// CXP source tags have 16 bits and start again at zero.
pub(crate) const CXP_TAGS: i128 = 1 << 16;

/// The declarations about the recording as a whole.
pub(crate) fn recording(contents: &Contents) -> Vec<String> {
    let mut problems = Vec::new();
    let mut require = |holds: bool, problem: &str| {
        if !holds {
            problems.push(problem.to_owned());
        }
    };
    let (complete, valid) = (contents.capture_complete(), contents.valid());
    require(
        contents.completion_state().is_some(),
        "completion_state is not a known publication state",
    );
    require(
        complete.is_some(),
        "capture_complete must be a Boolean declaration",
    );
    require(valid.is_some(), "valid must be a Boolean declaration");

    let valid = valid == Some(true);
    if let Some(trigger) = &contents.trigger
        && trigger.attributes.contains("acknowledgement_failure")
    {
        let failure = trigger.attributes.text("acknowledgement_failure");
        require(
            failure.is_some(),
            "recording_trigger/acknowledgement_failure must be text",
        );
        require(
            !valid || failure.is_none_or(str::is_empty),
            "valid cannot be true with recording_trigger/acknowledgement_failure",
        );
    }
    let has_losses = contents.losses.as_ref().is_some_and(|l| !l.is_empty())
        || contents.evidence.as_ref().is_some_and(|e| !e.is_empty())
        || contents.unreadable_evidence > 0;
    require(
        !(valid && has_losses),
        "valid cannot be true with stored losses or failure evidence",
    );
    if let Some(complete) = complete {
        let published = contents.recording.text("completion_state") == Some("complete");
        require(
            complete || !published,
            "capture_complete must be true for complete publication",
        );
        require(
            complete || !valid,
            "valid cannot be true when capture_complete is false",
        );
        let cause = contents.recording.text("failure_cause");
        require(
            cause.is_some_and(|cause| cause.is_empty() == complete),
            "failure_cause must be present only for incomplete capture",
        );
    }

    let frames = |name| contents.configuration.attributes.integer(name);
    let (pre, post) = (frames("pre_trigger_frames"), frames("post_trigger_frames"));
    require(
        pre.is_some_and(|pre| pre >= 0),
        "pre_trigger_frames must be a nonnegative integer",
    );
    require(
        post.is_some_and(|post| post >= 1),
        "post_trigger_frames must be a positive integer",
    );
    if let (Some(pre), Some(post)) = (pre, post) {
        require(
            pre + post <= MAX_ROWS.into(),
            &format!("recording window exceeds {MAX_ROWS} observations"),
        );
    }
    require(
        !contents.recording.contains("trigger_frame_index"),
        "unexpected stored trigger_frame_index, derived from pre_trigger_frames",
    );
    problems
}

/// Numbers that follow from the window and the rows, so they are not stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DerivedCounts {
    pub(crate) expected_observations: u64,
    pub(crate) pre_trigger_observations: u64,
    pub(crate) post_trigger_observations: u64,
    pub(crate) available_frames: u64,
}

impl DerivedCounts {
    pub(crate) fn new(window: Window, observed: u64, images: u64) -> Self {
        Self {
            expected_observations: window.frames(),
            pre_trigger_observations: window.pre.min(observed),
            post_trigger_observations: observed.saturating_sub(window.pre),
            available_frames: images,
        }
    }
}

pub(crate) fn camera(
    camera: &Camera,
    window: Window,
    observed: u64,
    images: u64,
    capture_complete: bool,
) -> Vec<String> {
    let mut problems = Vec::new();
    let frames = window.frames();
    if observed > frames || images > frames {
        problems.push("observations or image rows exceed expected_observations".into());
    }
    // A failed frame has an observation but no image. A recording can also have
    // images only.
    let retained = if observed > 0 { observed } else { images };
    if capture_complete && retained != frames {
        problems.push("capture_complete contradicts the configured observation window".into());
    }
    let timed = camera.timing.as_ref();
    if timed.and_then(|timing| timing.integer("observed_frames")) != Some(observed.into()) {
        problems.push(format!("timing/observed_frames must be {observed}"));
    }
    for derived in [
        "expected_observations",
        "pre_trigger_observations",
        "post_trigger_observations",
        "available_frames",
    ] {
        if camera.attributes.contains(derived) {
            problems.push(format!(
                "unexpected stored {derived}, derived from window and row counts"
            ));
        }
    }
    problems
}

/// Every accepted observation has an image with the same frame ID.
pub(crate) fn observations(
    statuses: &DictionaryColumn,
    frame_ids: &[u64],
    available: &[bool],
    image_ids: &[u64],
    valid: bool,
) -> Result<(), &'static str> {
    if frame_ids.len() != statuses.len() || available.len() != statuses.len() {
        return Err("observations/frame_id row count does not match status");
    }
    if statuses.len() == 0 {
        return Ok(());
    }
    let mut images = image_ids.iter();
    let mut failed = false;
    for ((status, &id), &available) in statuses.iter().zip(frame_ids).zip(available) {
        let accepted = match status {
            "accepted" => true,
            "dropped" | "corrupt" | "incomplete" | "failed_buffer" => false,
            _ => return Err("observations/status has an unknown value"),
        };
        failed |= !accepted;
        if accepted && !available {
            return Err("accepted observations require an available frame_id");
        }
        if !available && id != 0 {
            return Err("unavailable observations/frame_id must have a zero placeholder");
        }
        if accepted && images.next() != Some(&id) {
            return Err("accepted observations/frame_id does not match image frame_id");
        }
    }
    if images.next().is_some() {
        return Err("accepted observation count does not match available_frames");
    }
    if valid && failed {
        return Err("valid cannot be true with failed observations");
    }
    Ok(())
}

/// Compares the counters with the images and the losses that the transport
/// reported. An invalid recording may keep a contradiction as evidence of what
/// went wrong, but then its frame positions are unknown.
pub(crate) fn accounting(
    counters: &Attributes,
    images: u64,
    window: Window,
    reported: &[&str],
) -> Vec<String> {
    let mut problems = Vec::new();
    let of_kind = |kinds: &[&str]| reported.iter().filter(|kind| kinds.contains(kind)).count();
    let expected = [
        ("accepted_frames", images),
        ("transport_events", reported.len() as u64),
        (
            "camera_dropped_frame_count",
            of_kind(&["dropped_frame"]) as u64,
        ),
        (
            "camera_frame_corrupt_count",
            of_kind(&["corrupt_frame"]) as u64,
        ),
        (
            "incomplete_frame_count",
            of_kind(&["incomplete_frame", "failed_buffer"]) as u64,
        ),
        ("framegrabber_buffer_count", window.frames()),
        ("framegrabber_overflow_count", 0),
        ("trigger_acknowledgement_failures", 0),
        ("period_limit_violations", 0),
    ];
    for (name, count) in expected {
        if counters.contains(name) && counters.integer(name) != Some(count.into()) {
            problems.push(format!("accounting/{name} must be {count}"));
        }
    }
    let tolerance = if counters.contains("trigger_count_tolerance") {
        counters.integer("trigger_count_tolerance")
    } else {
        Some(0)
    };
    let Some(tolerance) = tolerance.filter(|&tolerance| tolerance >= 0) else {
        problems.push("accounting/trigger_count_tolerance must be a nonnegative integer".into());
        return problems;
    };
    let frames = i128::from(window.frames());
    for name in ["expected_input_pulses", "generated_camera_triggers"] {
        let near = |count: i128| count >= 0 && count.abs_diff(frames) <= tolerance.unsigned_abs();
        if counters.contains(name) && !counters.integer(name).is_some_and(near) {
            problems.push(format!(
                "accounting/{name} must be within {tolerance} of {frames}"
            ));
        }
    }
    problems
}

/// The losses of one camera that its transport reported, not those that only
/// follow from a gap in the frame IDs.
pub(crate) fn reported_losses<'a>(evidence: &'a [Object], hardware_id: &str) -> Vec<&'a str> {
    evidence
        .iter()
        .filter(|entry| entry.get("camera_id").and_then(Value::as_str) == Some(hardware_id))
        .filter(|entry| entry.get("reported_by_transport") != Some(&Value::Bool(false)))
        .filter_map(|entry| entry.get("kind")?.as_str())
        .filter(|kind| is_frame_loss(kind))
        .collect()
}

/// The last frame before the trigger of each camera, or `None` if the file has
/// none and `may_be_empty`.
pub(crate) fn boundaries(
    contents: &Contents,
    may_be_empty: bool,
) -> Result<Option<BTreeMap<&str, u64>>, &'static str> {
    let missing = "missing last pre-trigger boundary evidence";
    let trigger = contents.trigger.as_ref().ok_or(missing)?;
    let names = trigger.boundary_cameras.as_ref().ok_or(missing)?;
    let ids = trigger.boundary_frame_ids.as_ref().ok_or(missing)?;
    if may_be_empty && names.is_empty() && ids.is_empty() {
        return Ok(None);
    }
    let by_name: BTreeMap<_, _> = names
        .iter()
        .map(String::as_str)
        .zip(ids.iter().copied())
        .collect();
    let stored: BTreeSet<_> = contents
        .cameras
        .iter()
        .map(|c| c.hardware_id.as_deref())
        .collect();
    if names.len() != ids.len()
        || by_name.len() != names.len()
        || !by_name.keys().map(|&name| Some(name)).eq(stored)
    {
        return Err("inconsistent boundary camera coverage");
    }
    Ok(Some(by_name))
}

/// Without frames before the trigger, the boundary is the ID before the first.
pub(crate) fn boundary(
    boundary: u64,
    frame_ids: &[u64],
    pre: u64,
    source: Option<&str>,
) -> Result<(), &'static str> {
    let first = frame_ids.first();
    let last_before = match pre.checked_sub(1) {
        Some(index) => frame_ids.get(index as usize).map(|&id| i128::from(id)),
        None => first.map(|&id| i128::from(id) - 1),
    };
    let mut expected = last_before.ok_or("boundary lies outside the recorded frames")?;
    if source == Some(CXP_SOURCE_TAG) {
        expected = expected.rem_euclid(CXP_TAGS);
    }
    if expected == boundary.into() {
        Ok(())
    } else {
        Err("last pre-trigger boundary contradicts ordinal positions")
    }
}

/// The configured cameras must be the stored ones, each in its own slot.
pub(crate) fn membership(cameras: &[Camera], configuration: &Object) -> Result<(), &'static str> {
    let mut configured = BTreeMap::new();
    for (name, details) in configuration {
        let Some(slot) = slot(name, "camera") else {
            continue;
        };
        let slot = slot.ok_or("invalid configured camera mapping")?;
        let details = details
            .as_object()
            .ok_or("invalid configured camera mapping")?;
        let hardware_id = details.get("hardware_id").and_then(Value::as_str);
        let hardware_id = hardware_id.ok_or("invalid configured camera hardware identity")?;
        if configured.insert(hardware_id, slot).is_some() {
            return Err("configured camera membership contradicts stored cameras");
        }
    }
    let stored: BTreeSet<_> = cameras.iter().map(|c| c.hardware_id.as_deref()).collect();
    if stored.len() != cameras.len() || configured.len() != cameras.len() {
        return Err("configured camera membership contradicts stored cameras");
    }
    for camera in cameras {
        let hardware_id = camera.hardware_id.as_deref();
        let slot_of_camera = hardware_id.and_then(|id| configured.get(id));
        let configured =
            slot_of_camera.ok_or("configured camera membership contradicts stored cameras")?;
        if slot(&camera.group, "Camera_").flatten() != Some(*configured) {
            return Err("configured camera slot contradicts stored camera group");
        }
    }
    Ok(())
}

/// The number in a name such as `Camera_3`. The outer `None` is another kind of
/// name, the inner one a number that is no slot.
pub(crate) fn slot(name: &str, prefix: &str) -> Option<Option<usize>> {
    let digits = name.strip_prefix(prefix)?;
    if digits.is_empty() || digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let number = digits.parse().ok();
    Some(number.filter(|number| (1..=MAX_CAMERAS).contains(number)))
}

/// The settings must describe the images that are really there.
pub(crate) fn settings(camera: &Camera, images: &StoredImages) -> Result<(), &'static str> {
    let problem = "image shape/pixel format contradict camera settings";
    let settings = camera.settings.as_ref().ok_or(problem)?;
    let format = camera
        .pixel_format()
        .ok_or("missing or unknown camera pixel format")?;
    let (height, width) = (i128::from(images.height), i128::from(images.width));
    let sample_bytes = camera
        .images
        .as_ref()
        .map(|images| images.sample_bytes.into());
    let region = settings.integers::<4>("roi");
    if settings.integer("bit_depth") == Some(format.significant_bits().into())
        && sample_bytes == Some(format.bytes_per_sample())
        && settings.integers("image_shape") == Some([height, width])
        && region.is_some_and(|[_, _, w, h]| [w, h] == [width, height])
    {
        Ok(())
    } else {
        Err(problem)
    }
}
