//! From the objects of a file to [`Contents`], with every rule checked once.

use crate::{
    budget::MetadataUse,
    consistency::{self, DerivedCounts, slot},
    container::{Container, Element, Filter, MAX_CHUNKS, Storage, Unreadable, product},
    contents::{
        Camera, Compression, Configuration, Contents, Counts, Observations, Omitted, Rejections,
        StoredImages, StoredJson, Trigger,
    },
    findings::Impact,
    images::{self, Images, MAX_FRAME_BYTES},
    json,
    loader::{Column, DictionaryColumn, Loader, MAX_ROWS},
    timeline,
    value::{Attributes, Value},
};
use cam_recorder_model::Orientation;
use sha2::{Digest, Sha256};
use std::collections::HashSet;

const VIDEO: &str = "/Video";
/// One image of every camera.
const MAX_GROUP_BYTES: u64 = 2 * MAX_FRAME_BYTES;
const MAX_ID_CHARACTERS: usize = 512;

const RECORDING: [&str; 5] = [
    "completion_state",
    "valid",
    "capture_complete",
    "failure_cause",
    "trigger_timestamp_ns",
];
const TRIGGER: [&str; 14] = [
    "event_id",
    "request_source",
    "configured_input",
    "decision",
    "request_detected_ns",
    "decision_timestamp_ns",
    "boundary_committed_ns",
    "acknowledgement_route_startup_validated",
    "acknowledgement_route_startup_json",
    "acknowledgement_high_started_ns",
    "acknowledgement_high_completed_ns",
    "acknowledgement_low_started_ns",
    "acknowledgement_low_completed_ns",
    "acknowledgement_failure",
];
const SETTINGS: [&str; 10] = [
    "roi",
    "image_shape",
    "pixel_format",
    "bit_depth",
    "exposure_time_us",
    "gain_db",
    "black_level",
    "gamma",
    "reverse_horizontal",
    "reverse_vertical",
];
const TIMING: [&str; 11] = [
    "configured_rate_hz",
    "observed_frames",
    "frame_id_gaps",
    "clock_source",
    "nonmonotonic_timestamps",
    "stall_count",
    "longest_interval_ns",
    "drift_ns",
    "interval_stddev_ns",
    "drift_ppm",
    "sustained_drift",
];
const OBSERVATIONS: [(&str, Column); 14] = [
    ("status", Column::U32),
    ("source", Column::U32),
    ("clock_source", Column::U32),
    ("device_clock_source", Column::U32),
    ("device_clock_reason", Column::U32),
    ("frame_id", Column::U64),
    ("frame_id_available", Column::Boolean),
    ("timestamp_ns", Column::I64),
    ("device_timestamp_ns", Column::U64),
    ("device_timestamp_available", Column::Boolean),
    ("raw_ticks", Column::U64),
    ("raw_ticks_available", Column::Boolean),
    ("tick_frequency_hz", Column::F64),
    ("received_timestamp_ns", Column::I64),
];
const REJECTIONS: [(&str, Column); 7] = [
    ("timestamp_ns", Column::I64),
    ("reason", Column::Text),
    ("source", Column::Text),
    ("decision_timestamp_ns", Column::I64),
    ("configured_input", Column::U32),
    ("acknowledgement_route_startup_json", Column::U32),
    ("acknowledgement_route_startup_validated", Column::Boolean),
];

/// Reads everything but the images of an indexed file that has the marker of a
/// recording. The second part says where the images of each camera are.
pub(crate) fn load(
    container: &Container,
    used: MetadataUse,
) -> (Contents, Vec<Option<Images>>, Loader<'_>) {
    let mut loader = Loader::new(container, used);
    let (contents, images) = loader.contents();
    (contents, images, loader)
}

impl Loader<'_> {
    fn contents(&mut self) -> (Contents, Vec<Option<Images>>) {
        let mut contents = Contents {
            layout: self.attributes(VIDEO, &[]),
            ..Contents::default()
        };
        if let Some(recording) = self.group(VIDEO, "recording", Some(Impact::Images)) {
            contents.recording = self.attributes(&recording, &RECORDING);
            contents.configuration = self.configuration(&recording);
            contents.losses = self.required_texts(&recording, "losses");
            (contents.evidence, contents.unreadable_evidence) = self.evidence(&recording);
            contents.rejections = self.rejections(&recording);
            contents.trigger = self
                .group(&recording, "recording_trigger", None)
                .map(|trigger| self.trigger(&trigger));
        }
        if contents.configuration.frame_rate().is_none() {
            let problem = "expected a positive configured rate";
            self.findings
                .add(Impact::Images, "configuration/fps", problem);
        }
        for problem in consistency::recording(&contents) {
            self.findings.add(Impact::Images, "recording", problem);
        }
        let images = self.cameras(&mut contents);
        self.check_boundaries(&contents);
        self.check_order(&contents);
        (contents, images)
    }

    fn required_texts(&mut self, group: &str, name: &str) -> Option<Vec<String>> {
        let texts = self.texts(group, name);
        self.note(Impact::Images, &format!("{group}/{name}"), texts)
    }

    /// Checks columns without reading them. They all describe the same rows.
    fn rows(
        &mut self,
        impact: Impact,
        group: &str,
        columns: &[(&str, Column)],
        reference: (&str, Option<u64>),
    ) {
        let mut lengths = Vec::new();
        for &(name, column) in columns {
            let dataset = self.column(group, name, column);
            if let Some(dataset) = self.note(impact, &format!("{group}/{name}"), dataset) {
                lengths.push((name, dataset.shape[0]));
            }
        }
        let (reference, expected) = reference;
        let of_reference = lengths.iter().find(|(name, _)| *name == reference);
        let Some(expected) = expected.or(of_reference.map(|&(_, length)| length)) else {
            return;
        };
        for (name, length) in lengths {
            if length != expected {
                let place = format!("{group}/{name}");
                let problem = format!("row count does not match {reference}");
                self.findings.add(impact, &place, problem);
            }
        }
    }

    /// Reads a column that [`Self::rows`] has checked, so that a wrong type is
    /// not reported twice.
    fn values<T>(
        &mut self,
        impact: Impact,
        group: &str,
        (name, column): (&str, Column),
        read: impl FnOnce(&mut Self, &str, &str) -> Result<T, Unreadable>,
    ) -> Option<T> {
        self.column(group, name, column).ok()?;
        let values = read(self, group, name);
        self.note(impact, &format!("{group}/{name}"), values)
    }

    fn configuration(&mut self, recording: &str) -> Configuration {
        let Some(group) = self.group(recording, "configuration", Some(Impact::Images)) else {
            return Configuration::default();
        };
        let required = ["fps", "pre_trigger_frames", "post_trigger_frames"];
        let mut attributes = self.attributes(&group, &required);
        let applied = self.stored_json(
            &mut attributes,
            "resolved_configuration_json",
            "configuration_sha256",
            Impact::Images,
        );
        let requested = self.stored_json(
            &mut attributes,
            "requested_configuration_json",
            "requested_configuration_sha256",
            Impact::Evidence,
        );
        let toml = format!("{group}/effective-session.toml");
        Configuration {
            attributes,
            applied,
            requested,
            has_effective_toml: Some(self.container.contains(&toml)),
        }
    }

    fn stored_json(
        &mut self,
        attributes: &mut Attributes,
        name: &str,
        digest_name: &str,
        impact: Impact,
    ) -> StoredJson {
        let place = format!("configuration/{name}");
        let text = match attributes.remove(name) {
            Some(Some(Value::Text(text))) => text,
            Some(_) => {
                self.findings.add(impact, &place, "expected readable text");
                return StoredJson::Unreadable;
            }
            None => {
                if attributes.contains(digest_name) {
                    let problem = format!("Cannot verify {digest_name} without {name}");
                    self.findings.add(Impact::Note, "", problem);
                }
                return StoredJson::Missing;
            }
        };
        match attributes.get(digest_name) {
            None => {
                let problem = format!("Cannot verify {name} without {digest_name}");
                self.findings.add(Impact::Note, "", problem);
            }
            Some(digest) => {
                if *digest != Value::Text(hexadecimal(&Sha256::digest(&text))) {
                    let problem = format!("does not match {digest_name}");
                    self.findings.add(Impact::Evidence, &place, problem);
                }
            }
        }
        let object = json::object(&text, &mut self.used).and_then(|object| {
            if object.get("schema_version") == Some(&2.into()) {
                Ok(object)
            } else {
                Err("unsupported resolved configuration schema".into())
            }
        });
        match self.note(impact, &place, object) {
            Some(object) => StoredJson::Object(object),
            None => StoredJson::Unreadable,
        }
    }

    /// The readable entries and the number of the others.
    fn evidence(&mut self, recording: &str) -> (Option<Vec<json::Object>>, u64) {
        let Some(texts) = self.required_texts(recording, "evidence") else {
            return (None, 0);
        };
        let mut entries = Vec::new();
        for (index, text) in texts.iter().enumerate() {
            let entry = json::object(text, &mut self.used);
            entries.extend(self.note(Impact::Images, &format!("evidence[{index}]"), entry));
        }
        let unreadable = (texts.len() - entries.len()) as u64;
        (Some(entries), unreadable)
    }

    fn rejections(&mut self, recording: &str) -> Rejections {
        let required = Some(Impact::Evidence);
        let Some(group) = self.group(recording, "rejected_triggers", required) else {
            return Rejections::default();
        };
        self.rows(Impact::Evidence, &group, &REJECTIONS, ("reason", None));
        for (name, column) in REJECTIONS {
            if column == Column::U32 {
                let column = (name, column);
                self.values(Impact::Evidence, &group, column, Self::dictionary);
            }
        }
        let [reasons, sources] = ["reason", "source"].map(|name| {
            let column = (name, Column::Text);
            self.values(Impact::Evidence, &group, column, Self::texts)
        });
        let attributes = self.attributes(&group, &["omitted_count", "limit"]);
        let count = reasons.as_ref().map(|reasons| reasons.len() as u64);
        let omitted = omitted(&attributes, count);
        match &omitted {
            None => {
                let problem = "invalid rejected request overflow metadata";
                self.findings.add(Impact::Evidence, &group, problem);
            }
            Some(Omitted { count: 0, .. }) => {}
            Some(Omitted { count, limit }) => {
                let problem = format!(
                    "HDF5 omitted {count} rejection details after the {limit} limit. \
                     See runtime.jsonl for the full history."
                );
                self.findings.add(Impact::Note, "", problem);
            }
        }
        Rejections {
            count,
            by_reason: reasons.map(|reasons| counts(&reasons)),
            by_source: sources.map(|sources| counts(&sources)),
            omitted,
        }
    }

    fn trigger(&mut self, group: &str) -> Trigger {
        let attributes = self.attributes(group, &TRIGGER);
        let [names, ids] = ["boundary_camera_id", "boundary_frame_id"];
        let cameras = self.texts(group, names);
        let boundary_cameras = self.note(Impact::Evidence, &format!("{group}/{names}"), cameras);
        let frame_ids = self.unsigned(group, ids);
        let boundary_frame_ids = self.note(Impact::Evidence, &format!("{group}/{ids}"), frame_ids);
        if let (Some(cameras), Some(ids)) = (&boundary_cameras, &boundary_frame_ids)
            && cameras.len() != ids.len()
        {
            let problem = "row count does not match boundary_camera_id";
            self.findings.add(
                Impact::Evidence,
                &format!("{group}/boundary_frame_id"),
                problem,
            );
        }
        Trigger {
            attributes,
            boundary_cameras,
            boundary_frame_ids,
        }
    }

    fn cameras(&mut self, contents: &mut Contents) -> Vec<Option<Images>> {
        let mut slots = Vec::new();
        let mut complete = true;
        for name in self.container.members(VIDEO).unwrap_or_default() {
            if name == "recording" {
                continue;
            }
            let place = format!("{VIDEO}/{name}");
            let problem = match slot(name, "Camera_") {
                Some(Some(number)) if self.container.members(&place).is_some() => {
                    slots.push((number, name));
                    continue;
                }
                Some(Some(_)) => format!("expected group: {name}"),
                _ => format!("unexpected video member: {name}"),
            };
            complete = false;
            self.findings.add(Impact::Images, &place, problem);
        }
        slots.sort();
        let mut chunks_left = MAX_CHUNKS;
        if slots.is_empty() {
            complete = false;
            let problem = "recording must have 1..16 cameras";
            self.findings.add(Impact::Images, VIDEO, problem);
        }
        let mut images = Vec::new();
        for (_, group) in slots {
            let (camera, of_camera) = self.camera(contents, group, &mut chunks_left);
            self.check_camera(contents, &camera, of_camera.as_ref());
            contents.cameras.push(camera);
            images.push(of_camera);
        }
        let identities: Vec<_> = contents.cameras.iter().map(|c| &c.hardware_id).collect();
        if identities.iter().collect::<HashSet<_>>().len() != identities.len() {
            let problem = "duplicate camera hardware identities";
            self.findings.add(Impact::Images, VIDEO, problem);
        }
        if let StoredJson::Object(applied) = &contents.configuration.applied
            && let Err(problem) = consistency::membership(&contents.cameras, applied)
        {
            complete = false;
            self.findings.add(Impact::Images, VIDEO, problem);
        }
        let found = || images.iter().flatten();
        let bytes = found().filter_map(Images::frame_bytes);
        if bytes.sum::<u64>() > MAX_GROUP_BYTES {
            let problem = "one image of every camera takes more than 64 MiB";
            self.findings.add(Impact::Images, VIDEO, problem);
        }
        if !images::are_separate(found()) {
            let problem = "two images share a part of the file";
            self.findings.add(Impact::Images, VIDEO, problem);
        }
        contents.camera_list_complete = complete;
        images
    }

    fn camera(
        &mut self,
        contents: &Contents,
        name: &str,
        chunks_left: &mut u64,
    ) -> (Camera, Option<Images>) {
        let group = format!("{VIDEO}/{name}");
        let attributes = self.attributes(&group, &[]);
        let hardware_id = attributes
            .text("id")
            .filter(|id| !id.is_empty() && id.chars().count() <= MAX_ID_CHARACTERS)
            .map(str::to_owned);
        if hardware_id.is_none() {
            let problem = "invalid camera hardware identity";
            self.findings.add(Impact::Images, &group, problem);
        }
        let (stored_images, images) = self.images(&group, chunks_left);
        let count = stored_images.as_ref().map(|images| images.count);
        let columns = [("frame_id", Column::U64), ("timestamp_ns", Column::I64)];
        self.rows(Impact::Images, &group, &columns, ("image row count", count));
        let column = ("frame_id", Column::U64);
        let frame_ids = self.values(Impact::Images, &group, column, Self::unsigned);
        self.check_times(&group);
        let mut frame_id_source = None;
        let path = format!("{group}/frame_id");
        if self.container.dataset(&path).is_some() {
            let attributes = self.attributes(&path, &[]);
            frame_id_source = attributes.text("source").map(str::to_owned);
            if frame_id_source.is_none() {
                let problem = "missing required attribute source";
                self.findings.add(Impact::Images, &path, problem);
            }
        }
        let settings = self.section(&group, "settings", Some(&SETTINGS));
        let mut timing = self.section(&group, "timing", Some(&TIMING));
        if let Some(timing) = &mut timing {
            self.read_long_integers(&format!("{group}/timing"), timing);
        }
        let mut camera = Camera {
            group: name.to_owned(),
            name: name.to_owned(),
            attributes,
            orientation: None,
            stored_orientation: None,
            stored_images,
            frame_id_source,
            settings,
            timing,
            accounting: self.section(&group, "accounting", None),
            observations: self.observations(&group, frame_ids.as_deref(), contents.valid()),
            hardware_id,
            frame_ids,
        };
        self.apply_configuration(&mut camera, &contents.configuration.applied);
        (camera, images)
    }

    /// Attributes in a group of their own, required if `required` names some.
    fn section(
        &mut self,
        camera: &str,
        name: &str,
        required: Option<&[&str]>,
    ) -> Option<Attributes> {
        let group = self.group(camera, name, required.map(|_| Impact::Images))?;
        Some(self.attributes(&group, required.unwrap_or_default()))
    }

    fn images(
        &mut self,
        group: &str,
        chunks_left: &mut u64,
    ) -> (Option<StoredImages>, Option<Images>) {
        let path = format!("{group}/images");
        let Some(dataset) = self.container.dataset(&path) else {
            let problem = "missing required images dataset";
            self.findings.add(Impact::Images, group, problem);
            return (None, None);
        };
        let images = Images::find(self.container, dataset, chunks_left);
        let images = self.note(Impact::Images, &path, images);
        if let Some(problem) = images.as_ref().and_then(Images::missing) {
            // The others can still be shown.
            self.findings.add(Impact::Evidence, &path, problem);
        }
        let [count, height, width] = dataset.shape[..] else {
            return (None, None);
        };
        let (chunks, filters) = match &dataset.storage {
            Storage::Whole(_) => (None, &[][..]),
            Storage::Chunked { shape, filters, .. } => (Some(shape.clone()), &filters[..]),
        };
        let compression = filters.iter().find_map(|filter| match filter {
            Filter::Deflate { level } => Some(Compression::Gzip { level: *level }),
            Filter::Lzf => Some(Compression::Lzf),
            Filter::Other(_) => Some(Compression::Unknown),
            Filter::Shuffle { .. } | Filter::Fletcher32 => None,
        });
        let stored = StoredImages {
            count,
            height,
            width,
            sample_type: sample_type(&dataset.element),
            bytes: dataset.element.bytes().and_then(|bytes| {
                let pixels = u128::from(product(&[height, width])?);
                pixels.checked_mul(count.into())?.checked_mul(bytes.into())
            }),
            chunks,
            compression,
            shuffled: filters.iter().any(|f| matches!(f, Filter::Shuffle { .. })),
            checksums: filters.contains(&Filter::Fletcher32),
        };
        (Some(stored), images)
    }

    /// Integers that can be too long for HDF5 are stored as text then.
    fn read_long_integers(&mut self, place: &str, timing: &mut Attributes) {
        for name in ["drift_ns", "frame_id_gaps", "longest_interval_ns"] {
            let Some(text) = timing.text(name) else {
                continue;
            };
            let digits = text.strip_prefix('-').unwrap_or(text);
            let number = text
                .parse()
                .ok()
                .filter(|_| digits.bytes().all(|byte| byte.is_ascii_digit()));
            match number {
                Some(number) => timing.insert(name.to_owned(), Some(Value::Integer(number))),
                None => {
                    let problem = format!("invalid timing integer {name}");
                    self.findings.add(Impact::Images, place, problem);
                }
            }
        }
    }

    fn observations(
        &mut self,
        camera: &str,
        image_ids: Option<&[u64]>,
        valid: Option<bool>,
    ) -> Observations {
        let Some(group) = self.group(camera, "observations", Some(Impact::Images)) else {
            return Observations::default();
        };
        self.rows(Impact::Images, &group, &OBSERVATIONS, ("status", None));
        let mut texts = |name| {
            self.values(
                Impact::Images,
                &group,
                (name, Column::U32),
                Self::dictionary,
            )
        };
        let statuses = texts("status");
        texts("source");
        texts("device_clock_reason");
        let clocks = texts("clock_source");
        let device_clocks = texts("device_clock_source");

        // Without losses both groups have the same columns. Reading them twice
        // would use up the memory limit of long recordings of many cameras.
        let is_shared = |name| self.container.is_same_data(camera, &group, name);
        let [has_shared_times, has_shared_ids] = ["timestamp_ns", "frame_id"].map(is_shared);
        if !has_shared_times {
            self.check_times(&group);
        }
        let column = ("frame_id", Column::U64);
        let own_ids = (!has_shared_ids)
            .then(|| self.values(Impact::Images, &group, column, Self::unsigned))
            .flatten();
        let frame_ids = if has_shared_ids {
            image_ids
        } else {
            own_ids.as_deref()
        };
        let mut flags = |name| {
            self.values(
                Impact::Images,
                &group,
                (name, Column::Boolean),
                Self::booleans,
            )
        };
        let available = flags("frame_id_available");
        let count_of = |flags: Option<Vec<bool>>| {
            flags.map(|flags| flags.into_iter().filter(|&flag| flag).count() as u64)
        };
        let with_device_timestamp = count_of(flags("device_timestamp_available"));
        let with_raw_ticks = count_of(flags("raw_ticks_available"));
        if let (Some(statuses), Some(ids), Some(available), Some(image_ids)) =
            (&statuses, frame_ids, &available, image_ids)
        {
            let valid = valid == Some(true);
            let result = consistency::observations(statuses, ids, available, image_ids, valid);
            self.note(Impact::Images, &group, result.map_err(Unreadable::from));
        }
        let count_texts = |texts: Option<DictionaryColumn>| texts.map(|texts| texts.counts());
        Observations {
            count: statuses.as_ref().map(|statuses| statuses.len() as u64),
            by_status: count_texts(statuses),
            clock_sources: count_texts(clocks),
            device_clock_sources: count_texts(device_clocks),
            with_device_timestamp,
            with_raw_ticks,
        }
    }

    /// Every recorder refuses a frame that is not later than the one before.
    fn check_times(&mut self, group: &str) {
        let column = ("timestamp_ns", Column::I64);
        let times = self.values(Impact::Evidence, group, column, Self::signed);
        let is_later = |pair: &[i64]| pair[0] < pair[1];
        if times.is_some_and(|times| !times.windows(2).all(is_later)) {
            let place = format!("{group}/timestamp_ns");
            let problem = "the times of the frames do not increase";
            self.findings.add(Impact::Evidence, &place, problem);
        }
    }

    fn apply_configuration(&mut self, camera: &mut Camera, applied: &StoredJson) {
        let applied = match applied {
            StoredJson::Object(applied) => applied,
            StoredJson::Missing => {
                camera.orientation = Some(Orientation::Deg0);
                return;
            }
            StoredJson::Unreadable => return,
        };
        let of_camera = applied.iter().find(|(_, details)| {
            let configured = details.get("hardware_id").and_then(|id| id.as_str());
            configured.is_some() && configured == camera.hardware_id.as_deref()
        });
        let Some((name, details)) = of_camera else {
            return;
        };
        camera.name.clone_from(name);
        camera.stored_orientation = details.get("orientation_degrees").cloned();
        let degrees = camera.stored_orientation.as_ref().and_then(|d| d.as_i64());
        camera.orientation = degrees.and_then(|degrees| degrees.try_into().ok());
        if camera.orientation.is_none() {
            let problem = "unsupported Camera Orientation";
            self.findings.add(Impact::Images, &camera.group, problem);
        }
    }

    fn check_camera(&mut self, contents: &Contents, camera: &Camera, images: Option<&Images>) {
        if let Some(images) = images
            && camera.settings.is_some()
        {
            let result = consistency::settings(camera, images).map_err(Unreadable::from);
            self.note(Impact::Images, &camera.group, result);
        }
        let Some(window) = contents.configuration.window() else {
            return;
        };
        let images = camera.stored_images.as_ref().map(|images| images.count);
        let (Some(observed), Some(images)) = (camera.observations.count, images) else {
            return;
        };
        let complete = contents.capture_complete() == Some(true);
        let mut problems = consistency::camera(camera, window, observed, images, complete);
        if contents.valid() == Some(true)
            && let Some(counters) = &camera.accounting
        {
            problems.extend(consistency::accounting(counters, images, window, &[]));
        }
        for problem in problems {
            self.findings.add(Impact::Images, &camera.group, problem);
        }
    }

    /// A lost frame makes a recording invalid.
    fn check_order(&mut self, contents: &Contents) {
        if contents.valid() != Some(true) {
            return;
        }
        for camera in &contents.cameras {
            let result = timeline::check_order(camera).map_err(Unreadable);
            self.note(Impact::Evidence, &camera.group, result);
        }
    }

    /// A contradiction leaves the images as they are, but not their positions.
    fn check_boundaries(&mut self, contents: &Contents) {
        let (Some(trigger), Some(true), Some(window)) = (
            &contents.trigger,
            contents.valid(),
            contents.configuration.window(),
        ) else {
            return;
        };
        if trigger.boundary_cameras.is_none() || trigger.boundary_frame_ids.is_none() {
            return;
        }
        let boundaries = match consistency::boundaries(contents, window.pre == 0) {
            Ok(Some(boundaries)) => boundaries,
            Ok(None) => return,
            Err(problem) => {
                let place = "/Video/recording/recording_trigger";
                self.findings.add(Impact::Evidence, place, problem);
                return;
            }
        };
        for camera in &contents.cameras {
            let boundary = camera
                .hardware_id
                .as_deref()
                .and_then(|id| boundaries.get(id));
            if let (Some(&boundary), Some(frame_ids)) = (boundary, &camera.frame_ids) {
                let source = camera.frame_id_source.as_deref();
                let result = consistency::boundary(boundary, frame_ids, window.pre, source);
                let result = result.map_err(Unreadable::from);
                self.note(Impact::Evidence, &camera.group, result);
            }
        }
    }
}

impl Camera {
    /// `None` as long as the window or a number of rows is unknown.
    pub(crate) fn derived_counts(&self, configuration: &Configuration) -> Option<DerivedCounts> {
        Some(DerivedCounts::new(
            configuration.window()?,
            self.observations.count?,
            self.stored_images.as_ref()?.count,
        ))
    }
}

fn omitted(attributes: &Attributes, rows: Option<u64>) -> Option<Omitted> {
    let count = u64::try_from(attributes.integer("omitted_count")?).ok()?;
    let limit = attributes.text("limit")?;
    let possible = match limit {
        "" => count == 0,
        "rows" => count > 0 && rows == Some(MAX_ROWS),
        "configured_input" | "acknowledgement_route_startup_json" => count > 0,
        _ => false,
    };
    possible.then(|| Omitted {
        count,
        limit: limit.to_owned(),
    })
}

fn counts(texts: &[String]) -> Counts {
    let mut counts = Counts::new();
    for text in texts {
        *counts.entry(text.clone()).or_default() += 1;
    }
    counts
}

fn hexadecimal(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The name that readers of the JSON report know from Python.
fn sample_type(element: &Element) -> String {
    use crate::container::ByteOrder::Big;
    let (kind, short, bytes, order) = match element {
        Element::Unsigned { bytes, order } => ("uint", 'u', bytes, order),
        Element::Signed { bytes, order } => ("int", 'i', bytes, order),
        Element::Float { bytes, order } => ("float", 'f', bytes, order),
        Element::Boolean => return "bool".into(),
        Element::Text { bytes, .. } => return format!("|S{bytes}"),
        Element::Unsupported(what) => return what.clone(),
    };
    if *order == Big && *bytes > 1 {
        format!(">{short}{bytes}")
    } else {
        format!("{kind}{}", 8 * bytes)
    }
}
