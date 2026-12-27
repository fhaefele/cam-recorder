//! The rules that connect the parts of a recording.
//!
//! A file says many things twice, and a damaged one contradicts itself there.
//! Each pair is compared in one place:
//!
//! | One place | The other | Compared by |
//! |---|---|---|
//! | `valid`, `capture_complete`, `completion_state`, `failure_cause` | each other, losses, evidence | [`recording`] |
//! | `fps` and the window | applied configuration | [`applied_window`] |
//! | window | rows of observations and images, `timing/observed_frames` | [`camera`] |
//! | observations: status, frame ID | images | [`observations`] |
//! | observations: time | images | [`times`] |
//! | observations without an image | evidence | [`reported`] |
//! | counters | images, window, evidence | [`accounting`] |
//! | boundary | frame IDs before the trigger | [`boundary`], and the timeline for the positions |
//! | boundary cameras, configured cameras, groups | each other | [`boundaries`], [`has_known_boundaries`], [`membership`] |
//! | settings | shape and type of the images | [`settings`] |
//! | exposure | `fps` | [`ranges`] |
//! | start of a command | its end | [`acknowledgement`] |
//! | settings, rate, source of the frames | applied configuration, `fps`, `frame_id/@source` | [`repeated`] |
//! | `losses`, stored cameras | evidence | [`evidence`], and the timeline if there are other losses |
//! | names of groups, columns and attributes | [`layout`] | the loader |
//! | number of rows of the columns of a group | each other | the loader |
//! | size of a value | its shape and type | the container |
//! | digest of the settings | settings, session file | the loader |
//! | session file | applied configuration | `session_file` |
//! | entries in the header of an object | their number, and the kind of the object | the container |
//! | index of the chunks | shape and storage of the images | the container and `images` |
//!
//! Not compared, because no image or position depends on it: the statistics in
//! `timing` with the times that they summarize, the values of a column with its
//! `*_available` column except for the frame IDs. The trigger time and the
//! clocks in `timing` and `observations` are different things.

use crate::{
    contents::{Camera, Configuration, Contents, Counts, Window},
    evidence::{describe, loss_of_status, reported_losses},
    images::Images,
    json::Object,
    layout,
    loader::{DictionaryColumn, MAX_ROWS},
    timeline::evidence_source,
    value::Attributes,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// Slots that a file can have. A recorder uses the first four.
const MAX_CAMERAS: usize = 16;

pub(crate) const CXP_SOURCE_TAG: &str = "cxp-source-tag";
/// CXP source tags have 16 bits and start again at zero.
pub(crate) const CXP_TAGS: i128 = 1 << 16;

pub(crate) const WRONG_BOUNDARY: &str = "last pre-trigger boundary contradicts ordinal positions";
/// The status of an observation with an image.
const ACCEPTED: &str = "accepted";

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
    for derived in layout::RECORDING.derived {
        require(
            !contents.recording.contains(derived),
            &format!("unexpected stored {derived}, derived from pre_trigger_frames"),
        );
    }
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
    for derived in layout::CAMERA.derived {
        if camera.attributes.contains(derived) {
            problems.push(format!(
                "unexpected stored {derived}, derived from window and row counts"
            ));
        }
    }
    problems
}

/// The rows of the observations of a camera that also stand somewhere else.
#[derive(Clone, Copy)]
pub(crate) struct Rows<'a> {
    pub(crate) statuses: &'a DictionaryColumn,
    pub(crate) frame_ids: &'a [u64],
    pub(crate) available: &'a [bool],
}

impl Rows<'_> {
    /// The ID of the last frame that was counted before the trigger.
    pub(crate) fn last_before_trigger(&self, window: Window) -> Option<u64> {
        let row = window.pre.checked_sub(1)? as usize;
        let id = self.frame_ids.get(row)?;
        self.available.get(row)?.then_some(*id)
    }
}

/// Every accepted observation has an image with the same frame ID.
pub(crate) fn observations(rows: Rows, image_ids: &[u64], valid: bool) -> Result<(), &'static str> {
    let Rows {
        statuses,
        frame_ids,
        available,
    } = rows;
    if frame_ids.len() != statuses.len() || available.len() != statuses.len() {
        return Err("observations/frame_id row count does not match status");
    }
    if statuses.len() == 0 {
        return Ok(());
    }
    let mut images = image_ids.iter();
    let mut failed = false;
    for ((status, &id), &available) in statuses.iter().zip(frame_ids).zip(available) {
        let accepted = status == ACCEPTED;
        if !accepted && loss_of_status(status).is_none() {
            return Err("observations/status has an unknown value");
        }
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

/// Every accepted observation has the time of its image. Their number is a
/// matter of [`observations`].
pub(crate) fn times(
    statuses: &DictionaryColumn,
    observed: &[i64],
    images: &[i64],
) -> Result<(), &'static str> {
    let rows = statuses.iter().zip(observed);
    let accepted = rows.filter(|(status, _)| *status == ACCEPTED);
    if accepted.zip(images).all(|((_, time), image)| time == image) {
        Ok(())
    } else {
        Err("accepted observations do not have the times of their images")
    }
}

/// The evidence lists the observations without an image in their order. It can
/// end early if there are too many for the file. Then [`Timeline`] misses them.
///
/// [`Timeline`]: crate::Timeline
pub(crate) fn reported(
    rows: Rows,
    contents: &Contents,
    hardware_id: &str,
) -> Result<(), &'static str> {
    let Some(evidence) = &contents.evidence else {
        return Ok(());
    };
    let ids = rows.frame_ids.iter().zip(rows.available);
    let mut failed = (0_u64..).zip(rows.statuses.iter()).zip(ids).filter_map(
        |((row, status), (&id, &available))| {
            Some((row, loss_of_status(status)?, available.then_some(id)))
        },
    );
    for (kind, entry) in reported_losses(evidence, hardware_id) {
        let number = |name| entry.get(name).and_then(Value::as_u64);
        let reported = number("expected_position").map(|row| (row, kind, number("frame_id")));
        if reported.is_none() || reported != failed.next() {
            return Err("evidence contradicts the observations without an image");
        }
    }
    if failed.next().is_some() && !losses_shortened(contents) {
        return Err("an observation without an image is missing from the evidence");
    }
    Ok(())
}

/// The writer reserves the last place in a full list for this notice.
fn losses_shortened(contents: &Contents) -> bool {
    contents
        .losses
        .as_ref()
        .and_then(|losses| losses.last())
        .and_then(|last| last.strip_suffix(" more losses do not fit into the recording"))
        .and_then(|count| count.parse::<u64>().ok())
        .is_some_and(|count| count > 0)
}

/// Counters can contradict a recording with losses, but none counts below zero.
pub(crate) fn counts(counters: &Attributes) -> impl Iterator<Item = String> {
    let names = layout::ACCOUNTING.optional.iter();
    names
        .filter(|name| **name != "source" && counters.get(name).is_some())
        .filter(|name| counters.integer(name).is_none_or(|count| count < 0))
        .map(|name| format!("accounting/{name} must be a nonnegative integer"))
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

/// Whether every boundary is about another stored camera.
pub(crate) fn has_known_boundaries(contents: &Contents) -> bool {
    let trigger = contents.trigger.as_ref();
    let names = trigger.and_then(|trigger| trigger.boundary_cameras.as_deref());
    let names = names.unwrap_or_default();
    names.iter().all(|name| is_stored(contents, name))
        && names.iter().collect::<BTreeSet<_>>().len() == names.len()
}

fn is_stored(contents: &Contents, hardware_id: &str) -> bool {
    let mut cameras = contents.cameras.iter();
    cameras.any(|camera| camera.hardware_id.as_deref() == Some(hardware_id))
}

/// Every entry of the evidence is about a stored camera, and `losses` has its
/// description in the same order. Other losses can stand between them.
pub(crate) fn evidence(contents: &Contents) -> Vec<&'static str> {
    let evidence = contents.evidence.as_deref().unwrap_or_default();
    let mut problems = Vec::new();
    let is_known = |entry: &Object| {
        let hardware_id = entry.get("camera_id").and_then(Value::as_str);
        hardware_id.is_some_and(|id| is_stored(contents, id))
    };
    if !evidence.iter().all(is_known) {
        problems.push("evidence is about a camera that is not stored");
    }
    if let Some(losses) = &contents.losses {
        let mut losses = losses.iter();
        let mut is_described = |entry| {
            let description = describe(entry);
            description.is_some_and(|description| losses.any(|loss| *loss == description))
        };
        if !evidence.iter().all(&mut is_described) {
            problems.push("losses do not describe the evidence");
        }
    }
    problems
}

/// The frame ID that the boundary must have if nothing was lost. Without frames
/// before the trigger, it is the one before the first.
pub(crate) fn last_before_trigger(frame_ids: &[u64], pre: u64) -> Result<i128, &'static str> {
    let last = match pre.checked_sub(1) {
        Some(index) => frame_ids.get(index as usize).map(|&id| id.into()),
        None => frame_ids.first().map(|&id| i128::from(id) - 1),
    };
    last.ok_or("boundary lies outside the recorded frames")
}

pub(crate) fn boundary(
    boundary: u64,
    last_before_trigger: i128,
    source: Option<&str>,
) -> Result<(), &'static str> {
    let mut expected = last_before_trigger;
    if source == Some(CXP_SOURCE_TAG) {
        expected = expected.rem_euclid(CXP_TAGS);
    }
    if expected == boundary.into() {
        Ok(())
    } else {
        Err(WRONG_BOUNDARY)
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
pub(crate) fn settings(camera: &Camera, images: &Images) -> Result<(), &'static str> {
    let problem = "image shape/pixel format contradict camera settings";
    let settings = camera.settings.as_ref().ok_or(problem)?;
    let format = camera
        .pixel_format()
        .ok_or("missing or unknown camera pixel format")?;
    let (height, width) = (i128::from(images.height), i128::from(images.width));
    let region = settings.integers::<4>("roi");
    if settings.integer("bit_depth") == Some(format.significant_bits().into())
        && usize::from(images.sample_bytes) == format.bytes_per_sample()
        && settings.integers("image_shape") == Some([height, width])
        && region.is_some_and(|[_, _, w, h]| [w, h] == [width, height])
    {
        Ok(())
    } else {
        Err(problem)
    }
}

/// The ranges that a camera can be set to. A setting that is not there at all is
/// a matter of the loader.
pub(crate) fn ranges(settings: &Attributes, frame_rate: Option<f64>) -> Vec<String> {
    let mut problems = Vec::new();
    for name in ["exposure_time_us", "gain_db", "black_level", "gamma"] {
        if settings.get(name).is_none() {
            continue;
        }
        let number = settings.number(name).filter(|number| number.is_finite());
        let range = match (name, number) {
            (_, None) => "a finite number",
            ("exposure_time_us" | "gamma", Some(number)) if number <= 0.0 => "positive",
            ("gain_db", Some(number)) if number < 0.0 => "at least 0",
            ("exposure_time_us", Some(exposure))
                if frame_rate.is_some_and(|rate| exposure > 1_000_000.0 / rate) =>
            {
                "at most the time between two frames"
            }
            _ => continue,
        };
        problems.push(format!("settings/{name} must be {range}"));
    }
    for name in ["reverse_horizontal", "reverse_vertical"] {
        if settings.get(name).is_some() && settings.boolean(name).is_none() {
            problems.push(format!("settings/{name} must be a Boolean"));
        }
    }
    if let Some([x, y, ..]) = settings.integers::<4>("roi")
        && (x < 0 || y < 0)
    {
        problems.push("settings/roi must start inside the sensor".into());
    }
    problems
}

/// Counts, lengths of time and rates are never negative, whatever happened
/// during a recording. The drift of a clock can be. A rate that nobody could
/// measure is not a number.
pub(crate) fn statistics(timing: &Attributes) -> impl Iterator<Item = String> {
    [
        "frame_id_gaps",
        "nonmonotonic_timestamps",
        "stall_count",
        "longest_interval_ns",
        "interval_stddev_ns",
        "observed_rate_hz",
        "receive_rate_hz",
        "segment_rate_hz",
    ]
    .into_iter()
    .filter(|name| timing.get(name).is_some())
    .filter(|name| {
        let number = timing.number(name);
        number.is_none_or(|number| number < 0.0)
    })
    .map(|name| format!("timing/{name} must be a nonnegative number"))
}

/// The recorder counts the changes of its settings from 0 on.
pub(crate) fn revision(configuration: &Attributes) -> Result<(), &'static str> {
    let name = "configuration_revision";
    let revision = configuration.integer(name);
    if configuration.contains(name) && revision.is_none_or(|revision| revision < 0) {
        return Err("configuration_revision must be a nonnegative integer");
    }
    Ok(())
}

/// A command that is not completed has the time 0 there. The times of different
/// steps are not compared.
pub(crate) fn acknowledgement(trigger: &Attributes) -> impl Iterator<Item = String> {
    let time = |name: String| trigger.integer(&name);
    ["high", "low"]
        .into_iter()
        .filter(move |level| {
            let started = time(format!("acknowledgement_{level}_started_ns"));
            let completed = time(format!("acknowledgement_{level}_completed_ns"));
            completed.is_some_and(|completed| completed != 0 && started > Some(completed))
        })
        .map(|level| format!("acknowledgement_{level}_completed_ns is before its start"))
}

/// The attributes of the configuration that are also in its JSON. Yields the
/// names of those that differ.
pub(crate) fn applied_window(configuration: &Configuration) -> impl Iterator<Item = &'static str> {
    [
        ("fps", "hardware", "frame_rate_hz"),
        ("pre_trigger_frames", "recording", "pre_trigger_frames"),
        ("post_trigger_frames", "recording", "post_trigger_frames"),
    ]
    .into_iter()
    .filter(|(name, section, key)| {
        let applied = configuration.applied.object();
        let applied = applied.and_then(|applied| applied.get(*section)?.get(*key));
        differs(&configuration.attributes, name, applied)
    })
    .map(|(name, ..)| name)
}

/// What the file says twice about a camera, apart from its images.
pub(crate) fn repeated(camera: &Camera, configuration: &Configuration) -> Vec<String> {
    let mut problems = Vec::new();
    if let (Some(settings), Some(applied)) = (&camera.settings, configuration.applied.object()) {
        let of_camera = configured_camera(applied, camera).map(|(_, details)| details);
        for (name, _) in settings.iter() {
            // All cameras have the same pixel format.
            let section = if name == "pixel_format" {
                applied.get("camera")
            } else {
                of_camera
            };
            if differs(
                settings,
                name,
                section.and_then(|section| section.get(name)),
            ) {
                problems.push(format!(
                    "settings/{name} contradicts the applied configuration"
                ));
            }
        }
    }
    if let (Some(timing), Some(rate)) = (&camera.timing, configuration.frame_rate())
        && timing.get("configured_rate_hz").is_some()
        && timing.number("configured_rate_hz") != Some(rate)
    {
        problems.push("timing/configured_rate_hz contradicts configuration/fps".into());
    }
    let Some(source) = evidence_source(camera.frame_id_source.as_deref()) else {
        return problems;
    };
    let contradicts = "contradicts the source of frame_id";
    if let Some(counters) = &camera.accounting
        && counters.get("source").is_some()
        && counters.text("source") != Some(source)
    {
        problems.push(format!("accounting/source {contradicts}"));
    }
    let mut sources = camera.observations.sources.iter().flat_map(Counts::keys);
    if sources.any(|stored| stored != source) {
        problems.push(format!("observations/source {contradicts}"));
    }
    problems
}

/// Whether both exist and are not the same.
fn differs(attributes: &Attributes, name: &str, applied: Option<&Value>) -> bool {
    let stored = attributes.get(name);
    stored
        .zip(applied)
        .is_some_and(|(stored, applied)| !stored.is(applied))
}

/// The name and the settings of a camera in the applied or requested
/// configuration.
pub(crate) fn configured_camera<'a>(
    configuration: &'a Object,
    camera: &Camera,
) -> Option<(&'a String, &'a Value)> {
    configuration.iter().find(|(_, details)| {
        let configured = details.get("hardware_id").and_then(Value::as_str);
        configured.is_some() && configured == camera.hardware_id.as_deref()
    })
}
