//! Which image belongs to which position around the trigger.

use crate::{
    consistency::{self, CXP_SOURCE_TAG, CXP_TAGS},
    contents::{Camera, Contents, Window},
    evidence::{describe, is_frame_loss, reported_losses},
    json::Object,
};
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// Losses can stretch a recording over its window, but not without end.
const MAX_POSITIONS: i128 = 4 << 20;

const SDK_DMA_NUMBER: &str = "sdk-dma-number";
const GENTL_DELIVERY_COUNTER: &str = "gentl-delivery-counter";
const PYLON_IMAGE_NUMBER: &str = "pylon-image-number";
const UNKNOWN: &str = "unknown";

type Result<T> = std::result::Result<T, String>;

/// The common positions of all cameras. Position 0 is the first one. A position
/// is a place in the recorded order. It does not prove that the cameras exposed
/// at the same time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Timeline {
    first: i64,
    positions: u64,
    cameras: Vec<CameraPositions>,
}

/// The position of every image relative to the trigger, in ascending order.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CameraPositions(Vec<i64>);

impl Timeline {
    /// The number of positions, with and without images.
    pub fn len(&self) -> u64 {
        self.positions
    }

    pub fn is_empty(&self) -> bool {
        self.positions == 0
    }

    /// The first position relative to the trigger frame, which has 0.
    pub fn first_trigger_relative(&self) -> i64 {
        self.first
    }

    /// The image of a camera at a position, or `None` if this frame was lost.
    /// Cameras count as in [`Contents::cameras`].
    pub fn image(&self, camera: usize, position: u64) -> Option<u64> {
        if position >= self.positions {
            return None;
        }
        let relative = self.first.checked_add_unsigned(position)?;
        let row = self.cameras.get(camera)?.0.binary_search(&relative).ok()?;
        Some(row as u64)
    }

    /// Derives the positions, or says why they are unknown.
    pub(crate) fn new(contents: &Contents) -> Result<Self> {
        let window = contents
            .configuration
            .window()
            .ok_or("the recording window is unknown")?;
        if contents.valid() == Some(true) {
            return Self::from_order(contents, window);
        }
        let evidence = contents.evidence.as_deref().unwrap_or_default();
        check_accounting(contents, window, evidence)?;
        check_losses(contents, evidence)?;
        if evidence.is_empty() {
            // A failed acknowledgement does not lose frames.
            require_boundaries(contents)?;
            return Self::from_order(contents, window);
        }
        Self::from_losses(contents, window, evidence)
    }

    /// Without losses, the images are the positions of the window.
    fn from_order(contents: &Contents, window: Window) -> Result<Self> {
        let boundaries = match contents.trigger {
            Some(_) => consistency::boundaries(contents, window.pre == 0)?,
            None => None,
        };
        for camera in &contents.cameras {
            let ids = frame_ids(camera)?;
            if ids.len() as u64 != window.frames() {
                return Err("stored frame count contradicts recording window".into());
            }
            let source = camera.frame_id_source.as_deref();
            let counter = Counter::new(source, 0)?;
            let boundary = camera.hardware_id.as_deref().zip(boundaries.as_ref());
            if let Some((id, boundaries)) = boundary {
                let boundary = boundaries
                    .get(id)
                    .ok_or("inconsistent boundary camera coverage")?;
                let last = consistency::last_before_trigger(ids, window.pre)?;
                consistency::boundary(*boundary, last, source)?;
            }
            counter.check_sequence(ids)?;
        }
        // The rules of the window keep both numbers far below 2^63.
        let first = -(window.pre as i64);
        let positions = (first..window.post as i64).collect();
        Ok(Self {
            first,
            positions: window.frames(),
            cameras: vec![CameraPositions(positions); contents.cameras.len()],
        })
    }

    /// With losses, the frame IDs say where an image belongs, and every position
    /// without an image needs an entry in the evidence.
    fn from_losses(contents: &Contents, window: Window, evidence: &[Object]) -> Result<Self> {
        let boundaries = require_boundaries(contents)?;
        for entry in evidence {
            let known = contents
                .cameras
                .iter()
                .any(|camera| is_about(entry, camera));
            if !known || !entry["kind"].as_str().is_some_and(is_frame_loss) {
                return Err("loss does not establish missing frame placement".into());
            }
        }
        let mut cameras = Vec::new();
        let (mut first, mut last) = (-i128::from(window.pre), i128::from(window.post) - 1);
        for camera in &contents.cameras {
            let hardware_id = camera.hardware_id.as_deref().unwrap_or_default();
            let boundary = *boundaries
                .get(hardware_id)
                .ok_or("inconsistent boundary camera coverage")?;
            let counter = Counter::new(camera.frame_id_source.as_deref(), boundary)
                .ok()
                .filter(|counter| counter.evidence_source.is_some())
                .ok_or_else(|| format!("{}: unknown frame identifier provenance", camera.name))?;
            let entries = evidence.iter().filter(|entry| is_about(entry, camera));
            let placed = place_camera(camera, window, &counter, entries)?;
            first = first.min(placed.first);
            last = last.max(placed.last);
            cameras.push(CameraPositions(placed.images));
        }
        Ok(Self {
            first: first as i64,
            positions: (last - first + 1) as u64,
            cameras,
        })
    }
}

/// Fails if nobody knows how the frame IDs count, or if they jump without a
/// reason. A valid recording has none, and in another one the evidence must have
/// it for this camera. The Python recorder does not look for gaps in the numbers
/// of pylon, so there they do not make its statement wrong.
pub(crate) fn check_order(contents: &Contents) -> impl Iterator<Item = (&Camera, String)> {
    let evidence = contents.evidence.as_deref().unwrap_or_default();
    let is_valid = contents.valid() == Some(true);
    // The recorder counts the frames at the end and looks for gaps then. With
    // other losses, it is not certain that the evidence has all of them.
    let has_all_losses = !is_valid && check_losses(contents, evidence).is_ok();
    contents.cameras.iter().filter_map(move |camera| {
        let evidence = has_all_losses.then_some(evidence);
        let problem = check_camera_order(camera, is_valid, evidence).err()?;
        Some((camera, problem))
    })
}

/// `evidence` is there if it has all losses.
fn check_camera_order(camera: &Camera, is_valid: bool, evidence: Option<&[Object]>) -> Result<()> {
    let Some(source) = camera.frame_id_source.as_deref() else {
        return Ok(());
    };
    let counter = Counter::new(Some(source), 0)?;
    let ids = match &camera.frame_ids {
        Some(ids) if source != PYLON_IMAGE_NUMBER => ids,
        _ => return Ok(()),
    };
    // The recorder looks for gaps between all frames with a number.
    let observed = Some(&camera.observations.frame_ids).filter(|observed| !observed.is_empty());
    let observed = observed.unwrap_or(ids);
    // A lost frame has no image. A tag with a wrong high bit would
    // still give the expected step after wrapping.
    counter.check_range(&camera.observations.frame_ids)?;
    counter.check_range(ids)?;
    if is_valid {
        return counter.check_sequence(ids);
    }
    let evidence = evidence.filter(|_| counter.evidence_source.is_some());
    // Without its counters, the recorder did not look for gaps.
    if let (Some(evidence), Some(_)) = (evidence, &camera.accounting)
        && !explains_jumps(evidence, camera, observed, &counter)
    {
        return Err("a jump in the frame numbers has no evidence of a loss".into());
    }
    Ok(())
}

fn explains_jumps(evidence: &[Object], camera: &Camera, ids: &[u64], counter: &Counter) -> bool {
    let of_camera = || evidence.iter().filter(|entry| is_about(entry, camera));
    // The recorder saw that these numbers do not follow each other.
    let mismatches = of_camera().filter(|entry| !entry.contains_key("expected_frame_id"));
    let mismatches: BTreeSet<_> = mismatches.filter_map(neighbours).collect();
    let losses = of_camera().filter(|entry| entry["kind"].as_str().is_some_and(is_frame_loss));
    let lost = losses.filter_map(lost_frame_id);
    let lost: BTreeSet<_> = lost.filter(|&id| counter.has(id)).collect();
    let lost: Vec<_> = lost.into_iter().collect();
    // A counter can wrap at every image, so the losses are not walked for each.
    let lost_before = |id: u64| lost.partition_point(|&lost| lost < id);
    let lost_without_id = losses_without_id(evidence, camera, ids);
    (1..).zip(ids.windows(2)).all(|(next, pair)| {
        if mismatches.contains(&(pair[0], pair[1])) {
            return true;
        }
        let Some(step) = counter.step(pair[0], pair[1]) else {
            return false;
        };
        let after_first = lost.partition_point(|&lost| lost <= pair[0]);
        let between = if pair[0] < pair[1] {
            lost_before(pair[1]) - after_first
        } else {
            lost.len() - after_first + lost_before(pair[1])
        };
        let without_id = lost_without_id.get(&next).copied().unwrap_or(0);
        step - 1 - between as i128 <= without_id
    })
}

/// How many frames were lost without a number just before each of the known
/// numbers, by its index.
fn losses_without_id(evidence: &[Object], camera: &Camera, ids: &[u64]) -> BTreeMap<u64, i128> {
    let known: HashSet<_> = ids.iter().copied().collect();
    let hardware_id = camera.hardware_id.as_deref().unwrap_or_default();
    let losses = reported_losses(evidence, hardware_id).map(|(_, entry)| entry);
    // These are frames that count for the position, but not among the numbers.
    let unlisted =
        losses.filter(|entry| lost_frame_id(entry).is_none_or(|id| !known.contains(&id)));
    let mut counts = BTreeMap::new();
    for (unlisted_before, entry) in (0..).zip(unlisted) {
        let position = entry.get("expected_position").and_then(|row| row.as_u64());
        let next = position.and_then(|position| position.checked_sub(unlisted_before));
        if let (None, Some(next)) = (lost_frame_id(entry), next) {
            *counts.entry(next).or_default() += 1;
        }
    }
    counts
}

/// The numbers of the frames around a gap or another jump.
fn neighbours(entry: &Object) -> Option<(u64, u64)> {
    let id = |name| entry.get(name).and_then(|id| id.as_u64());
    id("previous_frame_id").zip(id("next_frame_id"))
}

/// The ID that a lost frame had or that would have been next.
fn lost_frame_id(entry: &Object) -> Option<u64> {
    let id = entry.get("expected_frame_id").or(entry.get("frame_id"));
    id.and_then(|id| id.as_u64())
}

/// What the evidence and the observations call the source of these frame IDs.
/// `None` if the file does not say it.
pub(crate) fn evidence_source(frame_id_source: Option<&str>) -> Option<&'static str> {
    Counter::new(frame_id_source, 0).ok()?.evidence_source
}

fn frame_ids(camera: &Camera) -> Result<&[u64]> {
    let ids = camera.frame_ids.as_deref();
    ids.ok_or_else(|| "the frame identifiers are unknown".into())
}

fn is_about(entry: &Object, camera: &Camera) -> bool {
    entry.get("camera_id").and_then(|id| id.as_str()) == camera.hardware_id.as_deref()
}

fn require_boundaries(contents: &Contents) -> Result<std::collections::BTreeMap<&str, u64>> {
    let boundaries = consistency::boundaries(contents, false)?;
    boundaries.ok_or_else(|| "inconsistent boundary camera coverage".into())
}

fn check_accounting(contents: &Contents, window: Window, evidence: &[Object]) -> Result<()> {
    for camera in &contents.cameras {
        let Some(counters) = &camera.accounting else {
            continue;
        };
        let images = frame_ids(camera)?.len() as u64;
        let hardware_id = camera.hardware_id.as_deref().unwrap_or_default();
        let reported: Vec<_> = reported_losses(evidence, hardware_id)
            .map(|(kind, _)| kind)
            .collect();
        if let Some(problem) = consistency::accounting(counters, images, window, &reported)
            .into_iter()
            .next()
        {
            return Err(format!("{}: {problem}", camera.name));
        }
    }
    Ok(())
}

/// The readable descriptions must be those of the evidence, so that nothing
/// happened that the evidence does not know.
fn check_losses(contents: &Contents, evidence: &[Object]) -> Result<()> {
    let descriptions: Option<Vec<_>> = evidence.iter().map(describe).collect();
    let mut descriptions = descriptions.ok_or("malformed loss evidence")?;
    let trigger = contents.trigger.as_ref();
    let failure = trigger.and_then(|t| t.attributes.text("acknowledgement_failure"));
    if let Some(failure) = failure.filter(|failure| !failure.is_empty()) {
        descriptions.push(format!(
            "Recording Trigger Acknowledgement failed: {failure}"
        ));
    }
    if descriptions.is_empty() {
        return Err("unexplained recording failure".into());
    }
    if contents.losses.as_ref() != Some(&descriptions) {
        return Err("unexplained or contradictory recording losses".into());
    }
    Ok(())
}

/// How the frame IDs of a camera count, relative to the last ID before the
/// trigger.
struct Counter {
    /// The value of `source` in the evidence of losses, if there can be any.
    evidence_source: Option<&'static str>,
    boundary: u64,
    wraps: bool,
}

impl Counter {
    fn new(source: Option<&str>, boundary: u64) -> Result<Self> {
        let evidence_source = match source {
            Some(SDK_DMA_NUMBER) => Some("framegrabber_sdk"),
            Some(GENTL_DELIVERY_COUNTER) => Some("cxp_framegrabber"),
            Some(PYLON_IMAGE_NUMBER) => Some("pylon_adapter"),
            Some(CXP_SOURCE_TAG) => Some("deterministic_cxp_fixture"),
            // Old files with nothing but images do not know their counter.
            Some(UNKNOWN) => None,
            _ => return Err("unsupported identifier provenance".into()),
        };
        Ok(Self {
            evidence_source,
            boundary,
            wraps: source == Some(CXP_SOURCE_TAG),
        })
    }

    fn has(&self, id: u64) -> bool {
        !self.wraps || i128::from(id) < CXP_TAGS
    }

    fn check_range(&self, ids: &[u64]) -> Result<()> {
        if ids.iter().all(|&id| self.has(id)) {
            Ok(())
        } else {
            Err("CXP source tag outside 16-bit range".into())
        }
    }

    fn check_sequence(&self, ids: &[u64]) -> Result<()> {
        self.check_range(ids)?;
        let consecutive = |pair: &[u64]| self.step(pair[0], pair[1]) == Some(1);
        if !ids.windows(2).all(consecutive) {
            return Err("frame identifier sequence contradicts ordinal positions".into());
        }
        Ok(())
    }

    /// The position relative to the trigger. A counter that wraps leaves only
    /// the nearest one possible.
    fn position(&self, id: u64) -> i128 {
        let distance = i128::from(id) - i128::from(self.boundary);
        if self.wraps {
            (distance + CXP_TAGS / 2).rem_euclid(CXP_TAGS) - CXP_TAGS / 2 - 1
        } else {
            distance - 1
        }
    }

    /// How far `next` lies after `previous`, or `None` if it does not.
    fn step(&self, previous: u64, next: u64) -> Option<i128> {
        let step = i128::from(next) - i128::from(previous);
        if self.wraps {
            let step = step.rem_euclid(CXP_TAGS);
            (1..CXP_TAGS / 2).contains(&step).then_some(step)
        } else {
            (step > 0).then_some(step)
        }
    }
}

struct Placed {
    images: Vec<i64>,
    first: i128,
    last: i128,
}

fn place_camera<'a>(
    camera: &Camera,
    window: Window,
    counter: &Counter,
    evidence: impl Iterator<Item = &'a Object>,
) -> Result<Placed> {
    let ids = frame_ids(camera)?;
    counter.check_range(&[counter.boundary])?;
    counter.check_range(ids)?;
    let images: Vec<_> = ids.iter().map(|&id| counter.position(id)).collect();
    if images.iter().any(|position| position.abs() > MAX_POSITIONS) {
        return Err("frame gap exceeds bounded timeline".into());
    }
    for (ids, positions) in ids.windows(2).zip(images.windows(2)) {
        if counter.step(ids[0], ids[1]) != Some(positions[1] - positions[0]) {
            return Err("duplicated, reset or ambiguous wrapped frame identifiers".into());
        }
    }
    let (first_image, last_image) = (images.first().copied(), images.last().copied());
    if let (true, Some(first), Some(last)) = (counter.wraps, first_image, last_image)
        && last - first >= CXP_TAGS / 2
    {
        return Err("ambiguous CXP wrap extent".into());
    }

    let mut lost = BTreeSet::new();
    let mut reported = Vec::new();
    let first = first_image.unwrap_or(0).min(-i128::from(window.pre));
    let mut last = last_image.unwrap_or(0).max(i128::from(window.post) - 1);
    for entry in evidence {
        let loss = Loss::new(entry, counter)?;
        if images.binary_search(&loss.position).is_ok() {
            return Err("loss evidence identifies a stored frame".into());
        }
        if !lost.insert(loss.position) {
            return Err("duplicate loss evidence".into());
        }
        // A reported failure takes a place in the window like an image does. A
        // gap only shows between two frames, which gives the end already.
        if loss.reported {
            reported.push(loss.position);
            last = last.max(loss.position);
        }
    }
    if (images.len() + reported.len()) as u64 != window.frames() {
        return Err("retained/failed observations contradict recording window".into());
    }
    // The last frame before the trigger gave the boundary its ID, and the
    // recorder counted the frames up to there. Gaps do not count.
    let counted = || images.iter().chain(&reported);
    let before = counted().filter(|&&position| position < 0).count() as u64;
    if before != window.pre || (before > 0 && !counted().any(|&position| position == -1)) {
        return Err(consistency::WRONG_BOUNDARY.into());
    }
    if last - first > MAX_POSITIONS {
        return Err("recording timeline exceeds size limit".into());
    }
    let without_image = last - first + 1 - images.len() as i128;
    let outside = lost
        .iter()
        .any(|position| !(first..=last).contains(position));
    if lost.len() as i128 != without_image || outside {
        return Err("missing positions lack complete placement evidence".into());
    }
    let mut observed = camera.observations.frame_ids.windows(2);
    if !observed.all(|ids| counter.step(ids[0], ids[1]).is_some()) {
        return Err("the frames did not arrive in the order of their frame identifiers".into());
    }
    Ok(Placed {
        // Every position is within `MAX_POSITIONS`.
        images: images.into_iter().map(|position| position as i64).collect(),
        first,
        last,
    })
}

struct Loss {
    position: i128,
    /// The transport reported it, it does not only follow from a gap.
    reported: bool,
}

impl Loss {
    fn new(entry: &Object, counter: &Counter) -> Result<Self> {
        if entry["source"].as_str() != counter.evidence_source {
            return Err("loss evidence contradicts identifier provenance".into());
        }
        let lost = lost_frame_id(entry)
            .filter(|&lost| counter.has(lost))
            .ok_or("failed observation has no placeable frame identifier")?;
        let position = counter.position(lost);
        let reported = entry.get("reported_by_transport") != Some(&false.into());
        if !reported {
            let between = neighbours(entry).is_some_and(|(before, after)| {
                counter.position(before) < position && position < counter.position(after)
            });
            if !between {
                return Err("contradictory inferred gap evidence".into());
            }
        }
        Ok(Self { position, reported })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        contents::{Configuration, Observations, Trigger},
        value::{Attributes, Value},
    };
    use proptest::prelude::*;
    use serde_json::json;

    fn attributes<const N: usize>(values: [(&str, Value); N]) -> Attributes {
        let mut attributes = Attributes::default();
        for (name, value) in values {
            attributes.insert(name.into(), Some(value));
        }
        attributes
    }

    /// The ID of the last frame before the trigger, for the first camera. Every
    /// further camera is 1000 later.
    const BOUNDARY: u64 = 500;

    /// A recording with 2 frames before the trigger and 3 from it on.
    fn recording(
        source: &str,
        valid: bool,
        cameras: &[&[u64]],
        evidence: serde_json::Value,
    ) -> Contents {
        let evidence: Vec<Object> = serde_json::from_value(evidence).unwrap();
        let names: Vec<_> = (0..cameras.len())
            .map(|index| format!("SYN-{index}"))
            .collect();
        let window = [
            ("pre_trigger_frames", Value::Integer(2)),
            ("post_trigger_frames", Value::Integer(3)),
        ];
        Contents {
            recording: attributes([("valid", Value::Boolean(valid))]),
            configuration: Configuration {
                attributes: attributes(window),
                ..Configuration::default()
            },
            losses: Some(evidence.iter().map(|e| describe(e).unwrap()).collect()),
            evidence: Some(evidence),
            trigger: Some(Trigger {
                attributes: Attributes::default(),
                boundary_cameras: Some(names.clone()),
                boundary_frame_ids: Some(
                    (0..)
                        .map(|n| BOUNDARY + 1000 * n)
                        .take(names.len())
                        .collect(),
                ),
            }),
            cameras: cameras
                .iter()
                .zip(names)
                .map(|(ids, name)| Camera {
                    group: name.clone(),
                    name: name.clone(),
                    attributes: Attributes::default(),
                    hardware_id: Some(name),
                    orientation: None,
                    stored_orientation: None,
                    stored_images: None,
                    frame_ids: Some(ids.to_vec()),
                    frame_id_source: Some(source.into()),
                    settings: None,
                    timing: None,
                    accounting: None,
                    observations: Observations::default(),
                })
                .collect(),
            ..Contents::default()
        }
    }

    fn lost(camera: usize, id: u64) -> serde_json::Value {
        json!({"kind": "corrupt_frame", "source": "pylon_adapter",
               "camera_id": format!("SYN-{camera}"), "frame_id": id})
    }

    fn gap(camera: usize, id: u64, before: u64, after: u64) -> serde_json::Value {
        json!({"kind": "dropped_frame", "source": "pylon_adapter",
               "camera_id": format!("SYN-{camera}"), "expected_frame_id": id,
               "previous_frame_id": before, "next_frame_id": after,
               "reported_by_transport": false})
    }

    fn images(timeline: &Timeline, camera: usize) -> Vec<Option<u64>> {
        (0..timeline.len())
            .map(|position| timeline.image(camera, position))
            .collect()
    }

    const PYLON: &str = PYLON_IMAGE_NUMBER;

    proptest! {
        #[test]
        fn reported_losses_leave_holes_exactly_where_they_happened(lost_frames in prop::collection::btree_set(0_u64..5, 1..5)) {
            let ids: Vec<_> = (0..5).filter(|p| !lost_frames.contains(p)).map(|p| 499 + p).collect();
            let evidence: Vec<_> = lost_frames.iter().map(|p| lost(0, 499 + p)).collect();
            let other = [1499, 1500, 1501, 1502, 1503];
            let contents = recording(PYLON, false, &[&ids, &other], evidence.into());
            let timeline = Timeline::new(&contents).unwrap();
            prop_assert_eq!((timeline.len(), timeline.first_trigger_relative()), (5, -2));
            for position in 0..5 {
                let image = timeline.image(0, position).map(|row| ids[row as usize]);
                let expected = (!lost_frames.contains(&position)).then_some(499 + position);
                prop_assert_eq!(image, expected);
                prop_assert_eq!(timeline.image(1, position), Some(position));
            }
        }
    }

    fn first_order(contents: &Contents) -> Result<()> {
        let problem = check_order(contents).next();
        problem.map_or(Ok(()), |(_, problem)| Err(problem))
    }

    #[test]
    fn a_jump_needs_evidence_of_its_camera() {
        const JUMP: &str = "a jump in the frame numbers has no evidence of a loss";
        let check = |source: &str, ids: &[u64], evidence: serde_json::Value| {
            let mut contents = recording(source, false, &[ids], evidence);
            let without_counters = first_order(&contents);
            assert_eq!(without_counters, Ok(()), "it says nothing about gaps");
            contents.cameras[0].accounting = Some(Attributes::default());
            first_order(&contents)
        };
        let unnumbered = |position: u64| {
            json!({"kind": "failed_buffer", "source": "framegrabber_sdk",
                   "camera_id": "SYN-0", "expected_position": position})
        };
        let mismatch = json!({"kind": "counter_mismatch", "source": "framegrabber_sdk",
            "camera_id": "SYN-0", "previous_frame_id": 502, "next_frame_id": 9});
        let elsewhere = lost(0, 400);
        let sound = [
            (vec![501, 502, 503], json!([lost(0, 504)])),
            (
                vec![501, 503, 506],
                json!([lost(0, 502), lost(0, 504), gap(0, 505, 503, 506)]),
            ),
            (vec![501, 504], json!([unnumbered(1), lost(0, 503)])),
            (vec![501, 504, 505], json!([lost(0, 502), unnumbered(2)])),
            (
                vec![501, 503, 505, 506],
                json!([unnumbered(1), unnumbered(3)]),
            ),
            (vec![502, 9], json!([mismatch])),
            (vec![501, 502, 9, 10], json!([mismatch])),
        ];
        for (ids, evidence) in sound {
            assert_eq!(check(SDK_DMA_NUMBER, &ids, evidence), Ok(()), "{ids:?}");
        }
        let unexplained = [
            (vec![501, 503], json!([elsewhere])),
            (vec![501, 503], json!([lost(1, 502)])),
            // This is the frame after the jump.
            (vec![501, 503], json!([lost(0, 503)])),
            (vec![501, 504], json!([unnumbered(1)])),
            // These frames were lost before and after the jump.
            (vec![501, 502, 504, 505], json!([unnumbered(1)])),
            (vec![501, 502, 504, 505], json!([unnumbered(3)])),
            (vec![501, 503], json!([unnumbered(0)])),
            // This explains the first jump only.
            (vec![501, 503, 506], json!([gap(0, 502, 501, 503)])),
            (vec![501, 503, 505], json!([unnumbered(1)])),
            // So does this.
            (vec![500, 502, 9], json!([mismatch])),
            (vec![502, 9, 11], json!([mismatch])),
            (vec![502, 501], json!([elsewhere])),
            (vec![501, 501], json!([elsewhere])),
        ];
        for (ids, evidence) in unexplained {
            let result = check(SDK_DMA_NUMBER, &ids, evidence.clone());
            assert_eq!(result, Err(JUMP.into()), "{ids:?}");
            assert_eq!(check(PYLON, &ids, evidence.clone()), Ok(()));
            assert_eq!(check(UNKNOWN, &ids, evidence), Ok(()));
        }
        // These start again at 0.
        let around = [lost(0, 65535), lost(0, 0)];
        assert_eq!(check(CXP_SOURCE_TAG, &[65534, 1], json!(around)), Ok(()));
        let [before, after] = around;
        for evidence in [
            json!([before]),
            json!([lost(0, 65534), after]),
            // No tag has this number.
            json!([before, lost(0, 65536)]),
        ] {
            let result = check(CXP_SOURCE_TAG, &[65534, 1], evidence);
            assert_eq!(result, Err(JUMP.into()));
        }
    }

    /// The recorder names the frames around the jump, also if one was lost.
    #[test]
    fn a_counter_can_start_again_at_a_lost_frame() {
        let evidence = json!([
            {"kind": "failed_buffer", "source": "framegrabber_sdk", "camera_id": "SYN-0",
             "frame_id": 9},
            {"kind": "counter_mismatch", "source": "framegrabber_sdk", "camera_id": "SYN-0",
             "previous_frame_id": 502, "next_frame_id": 9},
        ]);
        let mut contents = recording(SDK_DMA_NUMBER, false, &[&[501, 502, 10, 11]], evidence);
        let camera = &mut contents.cameras[0];
        camera.accounting = Some(Attributes::default());
        camera.observations.frame_ids = vec![501, 502, 9, 10, 11];
        assert_eq!(first_order(&contents), Ok(()));
        assert!(Timeline::new(&contents).is_err());
        contents.cameras[0].observations.frame_ids = vec![501, 502, 8, 10, 11];
        assert!(first_order(&contents).is_err());
    }

    /// The next tag after 501 is 502, and this has the same lower 16 bits.
    #[test]
    fn no_source_tag_has_more_than_16_bits_whatever_was_lost() {
        let ids = [501, 65536 + 502];
        for (valid, evidence) in [(true, json!([])), (false, json!([lost(1, 1502)]))] {
            let contents = recording(CXP_SOURCE_TAG, valid, &[&ids], evidence);
            let problem = "CXP source tag outside 16-bit range";
            assert_eq!(first_order(&contents), Err(problem.into()));
        }
    }

    /// The file says that it does not have all losses.
    #[test]
    fn a_jump_needs_no_evidence_if_there_are_other_losses() {
        let mut contents = recording(SDK_DMA_NUMBER, false, &[&[501, 503]], json!([lost(1, 502)]));
        contents.cameras[0].accounting = Some(Attributes::default());
        assert!(first_order(&contents).is_err());
        contents
            .losses
            .as_mut()
            .unwrap()
            .push("7 more losses".into());
        assert_eq!(first_order(&contents), Ok(()));
    }

    #[test]
    fn a_gap_that_nobody_reported_extends_the_timeline() {
        // Five frames were received, one more was missing between them.
        let ids = [499, 500, 501, 503, 504];
        let other = [1499, 1500, 1501, 1502, 1503];
        let evidence = json!([gap(0, 502, 501, 503)]);
        let timeline = Timeline::new(&recording(PYLON, false, &[&ids, &other], evidence)).unwrap();
        assert_eq!((timeline.len(), timeline.first_trigger_relative()), (6, -2));
        assert_eq!(
            images(&timeline, 0),
            [Some(0), Some(1), Some(2), None, Some(3), Some(4)]
        );
        // The other camera has no frame at the last position.
        assert_eq!(
            images(&timeline, 1),
            [Some(0), Some(1), Some(2), Some(3), Some(4), None]
        );
    }

    /// Images and reported losses are the frames that the recorder counted.
    #[test]
    fn a_wrong_boundary_shifts_no_camera_past_the_others() {
        let with_boundary = |ids: &[u64], evidence, boundary| {
            let other = [1499, 1500, 1501, 1502, 1503];
            let mut contents = recording(PYLON, false, &[ids, &other], evidence);
            let trigger = contents.trigger.as_mut().unwrap();
            trigger.boundary_frame_ids.as_mut().unwrap()[0] = boundary;
            Timeline::new(&contents)
        };
        let after = || json!([gap(0, 502, 501, 503)]);
        // The gap lies between the last frame before the trigger and the next.
        let at_trigger = || json!([gap(0, 501, 500, 502)]);
        let before = || json!([gap(0, 499, 498, 500)]);
        let last_lost = || json!([lost(0, 500)]);
        for (ids, evidence) in [
            (&[499, 500, 501, 503, 504][..], after as fn() -> _),
            (&[499, 500, 502, 503, 504], at_trigger),
            (&[498, 500, 501, 502, 503], before),
            (&[499, 501, 502, 503], last_lost),
        ] {
            for boundary in 497..505 {
                let timeline = with_boundary(ids, evidence(), boundary);
                assert_eq!(timeline.is_ok(), boundary == 500, "{ids:?} {boundary}");
            }
        }
    }

    #[test]
    fn source_tags_continue_after_their_wrap() {
        let mut contents = recording(CXP_SOURCE_TAG, true, &[&[65534, 65535, 0, 1, 2]], json!([]));
        let set_boundary = |contents: &mut Contents, boundary| {
            contents.trigger.as_mut().unwrap().boundary_frame_ids = Some(vec![boundary]);
        };
        set_boundary(&mut contents, 65535);
        assert_eq!(Timeline::new(&contents).unwrap().image(0, 2), Some(2));

        let loss = json!([{"kind": "failed_buffer", "source": "deterministic_cxp_fixture",
                           "camera_id": "SYN-0", "frame_id": 0}]);
        let mut contents = recording(CXP_SOURCE_TAG, false, &[&[65534, 65535, 1, 2]], loss);
        set_boundary(&mut contents, 65535);
        let timeline = Timeline::new(&contents).unwrap();
        assert_eq!(
            images(&timeline, 0),
            [Some(0), Some(1), None, Some(2), Some(3)]
        );

        // More than half a turn could also be less than one in the other
        // direction.
        let loss = json!([{"kind": "failed_buffer", "source": "deterministic_cxp_fixture",
                           "camera_id": "SYN-0", "frame_id": 501}]);
        let ids = [500 + 65536 - 16_000, 500, 17_500];
        let far = recording(CXP_SOURCE_TAG, false, &[&ids], loss);
        let problem = Timeline::new(&far).unwrap_err();
        assert_eq!(problem, "ambiguous CXP wrap extent");

        // Other counters have 64 bits, so there this is a jump backwards.
        let mut contents = recording(PYLON, true, &[&[65534, 65535, 0, 1, 2]], json!([]));
        set_boundary(&mut contents, 65535);
        assert!(Timeline::new(&contents).is_err());
    }

    #[test]
    fn positions_stay_unknown_unless_every_hole_is_explained() {
        let complete = [499, 500, 501, 502, 503];
        let refused = |valid, ids: &[u64], evidence| {
            Timeline::new(&recording(PYLON, valid, &[ids], evidence)).unwrap_err()
        };
        for (problem, valid, ids, evidence) in [
            (
                "contradicts ordinal",
                true,
                &[499, 500, 501, 503, 504][..],
                json!([]),
            ),
            ("frame count", true, &complete[1..], json!([])),
            (
                "boundary contradicts",
                true,
                &[500, 501, 502, 503, 504],
                json!([]),
            ),
            ("unexplained recording failure", false, &complete, json!([])),
            ("stored frame", false, &complete, json!([lost(0, 501)])),
            (
                "recording window",
                false,
                &[499, 500],
                json!([lost(0, 501)]),
            ),
            (
                "duplicate loss",
                false,
                &[499, 500, 503],
                json!([lost(0, 501), lost(0, 501)]),
            ),
            (
                "complete placement",
                false,
                &[499, 500, 501, 504, 505],
                json!([gap(0, 502, 501, 504)]),
            ),
            (
                "inferred gap",
                false,
                &[499, 500, 501, 503, 504],
                json!([gap(0, 502, 503, 504)]),
            ),
            ("reset", false, &[499, 500, 3, 4], json!([lost(0, 501)])),
            (
                "bounded timeline",
                false,
                &[499, 500, 501, u64::MAX],
                json!([lost(0, 502)]),
            ),
            (
                "exceeds size limit",
                false,
                &[499, 500, 502, 503],
                json!([lost(0, 501 + (5 << 20))]),
            ),
            (
                "identifier provenance",
                false,
                &[499, 500, 502, 503],
                json!([{"kind": "corrupt_frame", "source": "framegrabber_sdk",
                        "camera_id": "SYN-0", "frame_id": 501}]),
            ),
            (
                "missing frame placement",
                false,
                &complete,
                json!([lost(1, 501)]),
            ),
        ] {
            let found = refused(valid, ids, evidence);
            assert!(found.contains(problem), "{problem}: {found}");
        }
    }

    #[test]
    fn losses_must_be_the_descriptions_of_the_evidence() {
        let mut contents = recording(
            PYLON,
            false,
            &[&[499, 500, 502, 503]],
            json!([lost(0, 501)]),
        );
        assert!(Timeline::new(&contents).is_ok());
        contents
            .losses
            .as_mut()
            .unwrap()
            .push("something else".into());
        assert!(
            Timeline::new(&contents)
                .unwrap_err()
                .contains("contradictory recording losses")
        );
    }

    #[test]
    fn a_failed_acknowledgement_loses_no_frame() {
        let mut contents = recording(PYLON, false, &[&[499, 500, 501, 502, 503]], json!([]));
        let failure = attributes([("acknowledgement_failure", Value::Text("no answer".into()))]);
        contents.trigger.as_mut().unwrap().attributes = failure;
        contents.losses = Some(vec![
            "Recording Trigger Acknowledgement failed: no answer".into(),
        ]);
        let timeline = Timeline::new(&contents).unwrap();
        assert_eq!(images(&timeline, 0), [0, 1, 2, 3, 4].map(Some));
    }
}
