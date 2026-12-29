//! From the objects of a file to [`Contents`], with every rule checked once.

use crate::{
    budget::{MAX_METADATA_BYTES, MetadataUse},
    consistency::{self, DerivedCounts, Rows, slot},
    container::{Container, Element, Filter, Storage, Unreadable, product},
    contents::{
        Camera, CompletionState, Compression, Configuration, Contents, Counts, Observations,
        Omitted, Rejections, StoredImages, StoredJson, Trigger,
    },
    findings::Impact,
    images::{self, ChunkScan, Images},
    json,
    layout::{self, Column, MAX_GROUP_BYTES, MAX_ID_CHARACTERS},
    loader::{DictionaryColumn, Loader, MAX_ROWS},
    session_file, timeline,
    value::{Attributes, Value},
};
use cam_recorder_model::Orientation;
use sha2::{Digest, Sha256};
use std::collections::HashSet;

const VIDEO: &str = "/Video";

/// Reads everything but the images of an indexed file that has the marker of a
/// recording. The second part says where the images of each camera are.
pub(crate) fn load(
    container: &Container,
    used: MetadataUse,
) -> (Contents, Vec<Option<Images>>, Loader<'_>) {
    let mut loader = Loader::new(container, used);
    if let Some(problem) = container.cut_off() {
        loader.findings.add(Impact::Evidence, "", problem);
    }
    let (contents, images) = loader.contents();
    (contents, images, loader)
}

/// The columns of the images that the observations have too.
struct ImageColumns {
    frame_ids: Option<Vec<u64>>,
    /// The counter that the frame IDs come from.
    frame_id_source: Option<String>,
    times: Option<Vec<i64>>,
}

/// Keep the timestamps already read until the required metadata of every
/// camera has had its share of the inspection budget.
struct CameraData {
    images: Option<Images>,
    times: Option<Vec<i64>>,
}

impl Loader<'_> {
    fn contents(&mut self) -> (Contents, Vec<Option<Images>>) {
        let mut contents = Contents {
            layout: self.known_attributes(VIDEO, &layout::VIDEO),
            ..Contents::default()
        };
        for group in self.container.groups_with_more(VIDEO) {
            let problem = "the index of this group has more entries than it says";
            self.findings.add(Impact::Evidence, group, problem);
        }
        let mut disputed = HashSet::new();
        for (one, other) in self.container.same_objects(VIDEO) {
            if !layout::is_shared(one, other) {
                disputed.extend(self.container.address(one));
                let problem = format!("is the same HDF5 object as {one}");
                self.findings.add(Impact::Images, other, problem);
            }
        }
        if let Some(recording) = self.group(VIDEO, "recording", Some(Impact::Images)) {
            contents.recording = self.known_group(&recording, &layout::RECORDING);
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
        let revision = consistency::revision(&contents.configuration.attributes);
        self.note(
            Impact::Evidence,
            "configuration",
            revision.map_err(Unreadable::from),
        );
        for name in consistency::applied_window(&contents.configuration) {
            let place = format!("configuration/{name}");
            let problem = "contradicts the applied configuration";
            self.findings.add(Impact::Images, &place, problem);
        }
        for problem in consistency::recording(&contents) {
            self.findings.add(Impact::Images, "recording", problem);
        }
        let data = self.cameras(&mut contents);
        self.withhold_frame_ids(&mut contents.cameras, &disputed);
        for problem in consistency::evidence(&contents) {
            self.findings.add(Impact::Evidence, "recording", problem);
        }
        self.check_boundaries(&contents);
        self.check_order(&contents);
        if contents.valid() == Some(true)
            && contents.capture_complete() == Some(true)
            && contents.completion_state() == Some(CompletionState::Complete)
            && contents.camera_list_complete
            && self.findings.errors().next().is_none()
        {
            for (camera, data) in contents.cameras.iter_mut().zip(&data) {
                camera.observations.last_received_ns = self.last_receipt(camera, data);
            }
        }
        let images = data.into_iter().map(|camera| camera.images).collect();
        (contents, images)
    }

    /// Older recorders can use different timestamps for receipts and images.
    /// Only matching host times can confirm the end of a capture in its log.
    fn last_receipt(&mut self, camera: &Camera, data: &CameraData) -> Option<u64> {
        let times = data.times.as_deref()?;
        let count = times.len() as u64;
        let clocks = camera.observations.clock_sources.as_ref()?;
        if *times.first()? <= 0
            || clocks.get("host-monotonic") != Some(&count)
            || std::mem::size_of_val(times) as u64 > MAX_METADATA_BYTES - self.used.bytes_read
        {
            return None;
        }
        let group = format!("{VIDEO}/{}/observations", camera.group);
        let received = self.signed(&group, "received_timestamp_ns").ok()?;
        (received == times).then_some(*times.last()? as u64)
    }

    /// Nobody knows which camera a column belongs to if several have it.
    fn withhold_frame_ids(&self, cameras: &mut [Camera], disputed: &HashSet<u64>) {
        for camera in cameras {
            let column = format!("{VIDEO}/{}/frame_id", camera.group);
            let address = self.container.address(&column);
            if address.is_some_and(|address| disputed.contains(&address)) {
                camera.frame_ids = None;
                camera.observations.last_before_trigger = None;
            }
        }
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
        let mut attributes = self.known_group(&group, &layout::CONFIGURATION);
        let (applied, applied_is_damaged) = self.stored_json(
            &mut attributes,
            "resolved_configuration_json",
            "configuration_sha256",
            Impact::Images,
        );
        let (requested, _) = self.stored_json(
            &mut attributes,
            "requested_configuration_json",
            "requested_configuration_sha256",
            Impact::Evidence,
        );
        let toml = format!("{group}/effective-session.toml");
        let has_toml = self.container.contains(&toml);
        let session_file = has_toml.then(|| self.session_file(&toml, applied.object()));
        if let Some(Err(problem)) = &session_file {
            let impact = match problem {
                session_file::Problem::Contradiction(_) => Impact::Frames,
                _ => Impact::Evidence,
            };
            self.findings.add(impact, &toml, problem.reason());
        }
        if !has_toml && attributes.contains("configuration_sha256") {
            // The recorder writes both or none.
            let problem = "missing, but the file has configuration_sha256";
            self.findings.add(Impact::Evidence, &toml, problem);
        }
        Configuration {
            attributes,
            applied,
            applied_is_damaged,
            requested,
            has_effective_toml: Some(has_toml),
            session_file,
        }
    }

    fn session_file(
        &mut self,
        path: &str,
        applied: Option<&json::Object>,
    ) -> Result<String, session_file::Problem> {
        let text = self.text(path)?;
        session_file::check(&text, applied, &mut self.used)?;
        Ok(text)
    }

    /// The second part says whether the text or its digest is damaged.
    fn stored_json(
        &mut self,
        attributes: &mut Attributes,
        name: &str,
        digest_name: &str,
        impact: Impact,
    ) -> (StoredJson, bool) {
        let place = format!("configuration/{name}");
        let text = match attributes.remove(name) {
            Some(Some(Value::Text(text))) => text,
            Some(_) => {
                self.findings.add(impact, &place, "expected readable text");
                return (StoredJson::Unreadable, false);
            }
            None => {
                if attributes.contains(digest_name) {
                    let problem = format!("missing, but the file has {digest_name}");
                    self.findings.add(impact, &place, problem);
                }
                return (StoredJson::Missing, false);
            }
        };
        let mut is_damaged = false;
        match attributes.get(digest_name) {
            None => {
                let problem = format!("Cannot verify {name} without {digest_name}");
                self.findings.add(Impact::Note, "", problem);
            }
            Some(digest) => {
                is_damaged = *digest != Value::Text(hexadecimal(&Sha256::digest(&text)));
                if is_damaged {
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
        let stored = match self.note(impact, &place, object) {
            Some(object) => StoredJson::Object(object),
            None => StoredJson::Unreadable,
        };
        (stored, is_damaged)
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
        let columns = layout::REJECTIONS.columns;
        self.rows(Impact::Evidence, &group, columns, ("reason", None));
        for &(name, column) in columns {
            if column == Column::Dictionary {
                let column = (name, column);
                self.values(Impact::Evidence, &group, column, Self::dictionary);
            }
        }
        let [reasons, sources] = ["reason", "source"].map(|name| {
            let column = (name, Column::Text);
            self.values(Impact::Evidence, &group, column, Self::texts)
        });
        let attributes = self.known_group(&group, &layout::REJECTIONS);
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
        let attributes = self.known_group(group, &layout::TRIGGER);
        for problem in consistency::acknowledgement(&attributes) {
            self.findings.add(Impact::Evidence, group, problem);
        }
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

    fn cameras(&mut self, contents: &mut Contents) -> Vec<CameraData> {
        let mut slots = Vec::new();
        let mut complete = true;
        for name in self.container.members(VIDEO).unwrap_or_default() {
            if layout::VIDEO.has_member(name) {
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
        let mut scan = ChunkScan::new();
        if slots.is_empty() {
            complete = false;
            let problem = "recording must have 1..16 cameras";
            self.findings.add(Impact::Images, VIDEO, problem);
        }
        let mut data = Vec::new();
        for (_, group) in slots {
            let (camera, of_camera) = self.camera(contents, group, &mut scan);
            self.check_camera(contents, &camera, of_camera.images.as_ref());
            contents.cameras.push(camera);
            data.push(of_camera);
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
        let found = || data.iter().filter_map(|camera| camera.images.as_ref());
        let bytes = found().filter_map(Images::frame_bytes);
        if bytes.sum::<u64>() > MAX_GROUP_BYTES {
            let problem = "one image of every camera takes more than 64 MiB";
            self.findings.add(Impact::Images, VIDEO, problem);
        }
        let result = images::check_separate(found(), self.container.parts());
        self.note(Impact::Images, VIDEO, result);
        if self.container.recovering() {
            scan.exclude_disputed(data.iter_mut().filter_map(|camera| camera.images.as_mut()));
            for (camera, data) in contents.cameras.iter().zip(&data) {
                if let Some(images) = &data.images {
                    self.note_images(&format!("{VIDEO}/{}/images", camera.group), images);
                }
            }
        }
        contents.camera_list_complete = complete;
        data
    }

    fn camera(
        &mut self,
        contents: &Contents,
        name: &str,
        scan: &mut ChunkScan,
    ) -> (Camera, CameraData) {
        let group = format!("{VIDEO}/{name}");
        let attributes = self.known_group(&group, &layout::CAMERA);
        let hardware_id = attributes
            .text("id")
            .filter(|id| !id.is_empty() && id.chars().count() <= MAX_ID_CHARACTERS)
            .map(str::to_owned);
        if hardware_id.is_none() {
            let problem = "invalid camera hardware identity";
            self.findings.add(Impact::Images, &group, problem);
        }
        let (stored_images, images) = self.images(&group, scan);
        let count = stored_images.as_ref().map(|images| images.count);
        let columns = layout::CAMERA.columns;
        self.rows(Impact::Images, &group, columns, ("image row count", count));
        let column = ("frame_id", Column::U64);
        let mut columns = ImageColumns {
            frame_id_source: None,
            frame_ids: self.values(Impact::Images, &group, column, Self::unsigned),
            times: self.times(&group),
        };
        let path = format!("{group}/frame_id");
        if self.container.dataset(&path).is_some() {
            let attributes = self.known_attributes(&path, &layout::FRAME_ID);
            columns.frame_id_source = attributes.text("source").map(str::to_owned);
            if columns.frame_id_source.is_none() {
                let problem = "missing required attribute source";
                self.findings.add(Impact::Images, &path, problem);
            }
        }
        let required = Some(Impact::Images);
        let settings = self.section(&group, "settings", &layout::SETTINGS, required);
        let mut timing = self.section(&group, "timing", &layout::TIMING, required);
        if let Some(timing) = &mut timing {
            self.read_long_integers(&format!("{group}/timing"), timing);
        }
        let accounting = self.section(&group, "accounting", &layout::ACCOUNTING, None);
        let hardware = hardware_id.as_deref().unwrap_or_default();
        let observations = self.observations(&group, hardware, &columns, contents);
        self.check_latencies(&group, observations.count);
        let mut camera = Camera {
            group: name.to_owned(),
            name: name.to_owned(),
            attributes,
            orientation: None,
            stored_orientation: None,
            stored_images,
            frame_id_source: columns.frame_id_source,
            settings,
            timing,
            accounting,
            observations,
            hardware_id,
            frame_ids: columns.frame_ids,
        };
        self.apply_configuration(&mut camera, &contents.configuration);
        let data = CameraData {
            images,
            times: columns.times,
        };
        (camera, data)
    }

    /// Attributes in a group of their own. `missing` says what it means if there
    /// is none.
    fn section(
        &mut self,
        camera: &str,
        name: &str,
        layout: &layout::Group,
        missing: Option<Impact>,
    ) -> Option<Attributes> {
        let group = self.group(camera, name, missing)?;
        Some(self.known_group(&group, layout))
    }

    /// Not every recorder writes these. There is one for each observation.
    fn check_latencies(&mut self, camera: &str, observations: Option<u64>) {
        let group = format!("{camera}/accounting");
        for column in layout::ACCOUNTING.columns {
            if self.container.contains(&format!("{group}/{}", column.0)) {
                let reference = ("observations", observations);
                self.rows(Impact::Evidence, &group, &[*column], reference);
            }
        }
    }

    fn note_images(&mut self, path: &str, images: &Images) {
        if images.damaged_index {
            self.findings
                .add(Impact::Evidence, path, crate::container::DAMAGED_INDEX);
        }
        if let Some(problem) = images.hidden(self.container) {
            self.findings.add(Impact::Evidence, path, problem);
        }
        if let Some(problem) = images.missing(self.container) {
            // The others can still be shown.
            self.findings.add(Impact::Evidence, path, problem);
        }
    }

    fn images(
        &mut self,
        group: &str,
        scan: &mut ChunkScan,
    ) -> (Option<StoredImages>, Option<Images>) {
        let path = format!("{group}/images");
        let Some(dataset) = self.container.dataset(&path) else {
            let problem = "missing required images dataset";
            self.findings.add(Impact::Images, group, problem);
            return (None, None);
        };
        let images = Images::find(self.container, dataset, scan);
        let images = self.note(Impact::Images, &path, images);
        // Temporary files need every camera's address claims first.
        if !self.container.recovering()
            && let Some(images) = &images
        {
            self.note_images(&path, images);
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
        hardware_id: &str,
        images: &ImageColumns,
        contents: &Contents,
    ) -> Observations {
        let Some(group) = self.group(camera, "observations", Some(Impact::Images)) else {
            return Observations::default();
        };
        self.known_group(&group, &layout::OBSERVATIONS);
        let columns = layout::OBSERVATIONS.columns;
        self.rows(Impact::Images, &group, columns, ("status", None));
        let mut texts = |name| {
            self.values(
                Impact::Images,
                &group,
                (name, Column::Dictionary),
                Self::dictionary,
            )
        };
        let statuses = texts("status");
        let sources = texts("source");
        texts("device_clock_reason");
        let clocks = texts("clock_source");
        let device_clocks = texts("device_clock_source");

        // Without losses both groups have the same columns. Reading them twice
        // would use up the memory limit of long recordings of many cameras.
        let is_shared = |name| self.container.is_same_data(camera, &group, name);
        let [has_shared_times, has_shared_ids] = ["timestamp_ns", "frame_id"].map(is_shared);
        if !has_shared_times
            && let Some(times) = self.times(&group)
            && let (Some(statuses), Some(of_images)) = (&statuses, &images.times)
        {
            let result = consistency::times(statuses, &times, of_images);
            let place = format!("{group}/timestamp_ns");
            self.note(Impact::Frames, &place, result.map_err(Unreadable::from));
        }
        let column = ("frame_id", Column::U64);
        if !has_shared_ids {
            self.check_source(&format!("{group}/frame_id"), images);
        }
        let own_ids = (!has_shared_ids)
            .then(|| self.values(Impact::Images, &group, column, Self::unsigned))
            .flatten();
        let frame_ids = if has_shared_ids {
            images.frame_ids.as_deref()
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
        let mut last_before_trigger = None;
        if let (Some(statuses), Some(frame_ids), Some(available)) =
            (&statuses, frame_ids, &available)
        {
            let rows = Rows {
                statuses,
                frame_ids,
                available,
            };
            if let Some(image_ids) = &images.frame_ids {
                let valid = contents.valid() == Some(true);
                let result = consistency::observations(rows, image_ids, valid);
                self.note(Impact::Images, &group, result.map_err(Unreadable::from));
            }
            if contents.unreadable_evidence == 0 {
                let result = consistency::reported(rows, contents, hardware_id);
                self.note(Impact::Frames, &group, result.map_err(Unreadable::from));
            }
            last_before_trigger = contents
                .configuration
                .window()
                .and_then(|window| rows.last_before_trigger(window));
        }
        let count_texts = |texts: Option<DictionaryColumn>| texts.map(|texts| texts.counts());
        Observations {
            count: statuses.as_ref().map(|statuses| statuses.len() as u64),
            by_status: count_texts(statuses),
            sources: count_texts(sources),
            clock_sources: count_texts(clocks),
            device_clock_sources: count_texts(device_clocks),
            with_device_timestamp,
            with_raw_ticks,
            frame_ids: known_ids(own_ids, available),
            last_before_trigger,
            last_received_ns: None,
        }
    }

    /// Both columns of a camera have the numbers of the same counter.
    fn check_source(&mut self, frame_ids: &str, images: &ImageColumns) {
        let Some(column) = self.container.dataset(frame_ids) else {
            return;
        };
        let attributes = self.known_attributes(frame_ids, &layout::FRAME_ID);
        // Both recorders put the source on the image column alone when
        // a lost frame requires a longer column for observations.
        if !attributes.contains("source")
            && let Some(ids) = &images.frame_ids
            && column.shape == [ids.len() as u64]
        {
            self.findings.add(
                Impact::Frames,
                frame_ids,
                "missing required attribute source",
            );
        }
        let (own, of_images) = (attributes.get("source"), &images.frame_id_source);
        if let (Some(own), Some(of_images)) = (own, of_images)
            && *own != Value::Text(of_images.clone())
        {
            let problem = "source contradicts that of the images";
            self.findings.add(Impact::Frames, frame_ids, problem);
        }
    }

    /// Every recorder refuses a frame that is not later than the one before.
    fn times(&mut self, group: &str) -> Option<Vec<i64>> {
        let column = ("timestamp_ns", Column::I64);
        let times = self.values(Impact::Evidence, group, column, Self::signed)?;
        if !times.windows(2).all(|pair| pair[0] < pair[1]) {
            let place = format!("{group}/timestamp_ns");
            let problem = "the times of the frames do not increase";
            self.findings.add(Impact::Frames, &place, problem);
        }
        Some(times)
    }

    fn apply_configuration(&mut self, camera: &mut Camera, configuration: &Configuration) {
        let applied = match &configuration.applied {
            StoredJson::Object(applied) => applied,
            StoredJson::Missing => {
                camera.orientation = Some(Orientation::Deg0);
                return;
            }
            StoredJson::Unreadable => return,
        };
        let Some((name, details)) = consistency::configured_camera(applied, camera) else {
            return;
        };
        camera.name.clone_from(name);
        camera.stored_orientation = details.get("orientation_degrees").cloned();
        camera.orientation = orientation(details);
        if camera.orientation.is_none() {
            let problem = "unsupported Camera Orientation";
            self.findings.add(Impact::Images, &camera.group, problem);
        } else if configuration.applied_is_damaged {
            // The damage can be in the orientation, unless it stands elsewhere too.
            let requested = configuration.requested.object();
            let requested = requested.and_then(|r| consistency::configured_camera(r, camera));
            if requested.and_then(|(_, details)| orientation(details)) != camera.orientation {
                camera.orientation = None;
                let problem = "the Camera Orientation is uncertain, because the applied \
                               configuration is damaged and the requested one differs";
                self.findings.add(Impact::Images, &camera.group, problem);
            }
        }
    }

    fn check_camera(&mut self, contents: &Contents, camera: &Camera, images: Option<&Images>) {
        if let Some(settings) = &camera.settings {
            if let Some(images) = images {
                let result = consistency::settings(camera, images).map_err(Unreadable::from);
                self.note(Impact::Images, &camera.group, result);
            }
            let rate = contents.configuration.frame_rate();
            for problem in consistency::ranges(settings, rate) {
                self.findings.add(Impact::Images, &camera.group, problem);
            }
        }
        for problem in camera.timing.iter().flat_map(consistency::statistics) {
            self.findings.add(Impact::Evidence, &camera.group, problem);
        }
        // Those of a valid recording must have certain values.
        let counters = camera.accounting.as_ref();
        let counters = counters.filter(|_| contents.valid() != Some(true));
        for problem in counters.into_iter().flat_map(consistency::counts) {
            self.findings.add(Impact::Evidence, &camera.group, problem);
        }
        for problem in consistency::repeated(camera, &contents.configuration) {
            self.findings.add(Impact::Frames, &camera.group, problem);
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

    fn check_order(&mut self, contents: &Contents) {
        for (camera, problem) in timeline::check_order(contents) {
            self.findings.add(Impact::Frames, &camera.group, problem);
        }
    }

    /// A contradiction leaves the images as they are, but not their positions.
    fn check_boundaries(&mut self, contents: &Contents) {
        let (Some(trigger), Some(valid), Some(window)) = (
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
            // The last frame before the trigger can be one that was lost, and
            // then its ID can be unknown.
            Err(_) if !valid && consistency::has_known_boundaries(contents) => return,
            Err(problem) => {
                let place = "/Video/recording/recording_trigger";
                self.findings.add(Impact::Frames, place, problem);
                return;
            }
        };
        for camera in &contents.cameras {
            let boundary = camera
                .hardware_id
                .as_deref()
                .and_then(|id| boundaries.get(id));
            let last = match (camera.observations.last_before_trigger, &camera.frame_ids) {
                (Some(id), _) => Ok(id.into()),
                (None, Some(ids)) if valid => consistency::last_before_trigger(ids, window.pre),
                // After a loss the images do not say which frame was the last.
                _ => continue,
            };
            if let Some(&boundary) = boundary {
                let source = camera.frame_id_source.as_deref();
                let result = last.and_then(|last| consistency::boundary(boundary, last, source));
                let result = result.map_err(Unreadable::from);
                self.note(Impact::Frames, &camera.group, result);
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

fn orientation(settings: &serde_json::Value) -> Option<Orientation> {
    let degrees = settings.get("orientation_degrees")?.as_i64()?;
    degrees.try_into().ok()
}

fn known_ids(ids: Option<Vec<u64>>, available: Option<Vec<bool>>) -> Vec<u64> {
    let rows = ids
        .into_iter()
        .flatten()
        .zip(available.into_iter().flatten());
    rows.filter_map(|(id, available)| available.then_some(id))
        .collect()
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
    let (kind, bytes) = match element {
        Element::Unsigned { bytes } => ("uint", bytes),
        Element::Signed { bytes } => ("int", bytes),
        Element::Float { bytes } => ("float", bytes),
        Element::Boolean => return "bool".into(),
        Element::Text { bytes } => return format!("|S{bytes}"),
        Element::Unsupported(what) => return what.clone(),
    };
    format!("{kind}{}", 8 * bytes)
}
