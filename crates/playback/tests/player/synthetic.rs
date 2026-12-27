//! Writes synthetic recordings and the logs of their sessions.
//!
//! No two samples of an image are the same, and no two images of a recording
//! start with the same sample, see [`Camera::sample`].

use rust_hdf5::{
    DatatypeMessage, Filter, FilterPipeline, H5Dataset, H5File, H5Group, H5Type, types::HBool,
};
use serde_json::{Value, json};
use std::{fs, path::Path};

pub const RATE_HZ: f64 = 200.0;
pub const PERIOD_NS: u64 = 5_000_000;
const START_NS: u64 = 9_000_000_000;

#[derive(Clone)]
pub struct Camera {
    pub slot: u32,
    pub id: String,
    pub width: usize,
    pub height: usize,
    pub bits: u8,
    pub orientation: u32,
    pub exposure_us: f64,
    /// The setting beside the images, which can be damaged.
    pub stored_exposure_us: Option<f64>,
    /// Only the log of the session has it.
    pub readout_us: f64,
    pub first_id: u64,
    /// Samples that no compression makes smaller.
    pub is_noise: bool,
    /// Observed, on receipt and in the segment. Not every file has them.
    pub rates_hz: Option<[f64; 3]>,
    pub drift_ppm: f64,
    /// More than one image is read and decoded as a whole.
    pub images_per_chunk: usize,
    pub frames: Vec<Frame>,
}

#[derive(Clone, Copy)]
pub struct Frame {
    /// The pulse that caused it, counted from the first one of the recording.
    pub pulse: u64,
    /// How much later than usual it arrived.
    pub late_ns: u64,
    /// It arrived damaged and has no image.
    pub is_lost: bool,
    /// Nobody knows the number of this lost frame.
    pub has_no_id: bool,
    /// Bits of the stored timestamp that are not those of the clock.
    pub flipped_bits: u64,
    /// How much later the observation says that it arrived than its image does.
    pub host_error_ns: i64,
    /// Added to its number wherever the file has it.
    pub id_error: u64,
}

#[derive(Clone)]
pub struct Recording {
    /// A different brightness for each recording.
    pub shade: u16,
    pub pre: u64,
    pub cameras: Vec<Camera>,
    pub configured: bool,
    /// Added to the numbers of the last frames before the trigger.
    pub boundary_error: u64,
    pub drift_ns: i128,
    pub clock: &'static str,
    pub completion_state: &'static str,
}

impl Camera {
    pub fn new(slot: u32, pulses: impl IntoIterator<Item = u64>) -> Self {
        let frame = |pulse| Frame {
            pulse,
            late_ns: 0,
            is_lost: false,
            has_no_id: false,
            flipped_bits: 0,
            host_error_ns: 0,
            id_error: 0,
        };
        Self {
            slot,
            id: format!("SYN-{slot}"),
            width: 7,
            height: 5,
            bits: 8,
            orientation: 0,
            exposure_us: 1000.0,
            stored_exposure_us: None,
            readout_us: 2000.0,
            first_id: u64::from(slot) * 1000,
            is_noise: false,
            rates_hz: None,
            drift_ppm: 0.0,
            images_per_chunk: 1,
            frames: pulses.into_iter().map(frame).collect(),
        }
    }

    pub fn sample(&self, shade: u16, frame: usize, row: usize, column: usize) -> u16 {
        let place = row * self.width + column;
        if self.is_noise {
            // The step of the SplitMix64 generator.
            let mut mixed = (place as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            return (mixed >> (64 - self.bits)) as u16;
        }
        let start = usize::from(shade) + frame * 41 + self.slot as usize * 101;
        ((start + place) % (1 << self.bits)) as u16
    }

    /// All samples of a frame, row by row.
    pub fn samples(&self, shade: u16, frame: usize) -> Vec<u16> {
        let places = (0..self.height).flat_map(|row| (0..self.width).map(move |x| (row, x)));
        places
            .map(|(row, column)| self.sample(shade, frame, row, column))
            .collect()
    }

    /// Between two images, as the cameras of the recorder report it.
    fn shortest_period_us(&self) -> f64 {
        self.readout_us.max(self.exposure_us + 263.0)
    }

    fn time_ns(&self, frame: &Frame) -> u64 {
        let delay_ns = (self.exposure_us + self.readout_us) * 1000.0;
        START_NS + frame.pulse * PERIOD_NS + delay_ns as u64 + frame.late_ns
    }
}

impl Recording {
    pub fn new(cameras: Vec<Camera>) -> Self {
        Self {
            shade: 0,
            pre: 2,
            cameras,
            configured: true,
            boundary_error: 0,
            drift_ns: 0,
            clock: "sdk-dma-transfer",
            completion_state: "complete",
        }
    }

    /// Two cameras that answered the same ten pulses.
    pub fn simple(shade: u16) -> Self {
        let mut recording = Self::new(vec![Camera::new(1, 0..10), Camera::new(2, 0..10)]);
        recording.shade = shade;
        recording
    }

    /// Writes the recording and the log of a session that made only this one.
    pub fn write_with_log(&self, path: &Path) {
        self.write(path);
        fs::write(path.with_file_name("runtime.jsonl"), self.log(path)).unwrap();
    }

    /// Changes a sample of a stored image of 8 bits, but not its checksum.
    pub fn damage(&self, path: &Path, camera: usize, frame: usize) {
        let samples = self.cameras[camera].samples(self.shade, frame);
        let samples: Vec<_> = samples.iter().map(|&sample| sample as u8).collect();
        let mut content = fs::read(path).unwrap();
        let mut places = content.windows(samples.len());
        let place = places.position(|bytes| bytes == samples).unwrap();
        content[place] ^= 1;
        fs::write(path, content).unwrap();
    }

    pub fn log(&self, path: &Path) -> String {
        let hardware = json!({
            "board": {}, "camera_ids": self.ids(), "ports": {}, "grab_strategy": "one-by-one",
            "cameras": self.cameras.iter().map(|camera| (camera.id.clone(), json!({"camera": {
                "roi": [0, 0, camera.width, camera.height],
                "pixel_format": format!("Mono{}", camera.bits),
                "exposure_us": camera.exposure_us,
                "sensor_readout_time_us": camera.readout_us,
                "maximum_acquisition_rate_hz": 1e6 / camera.shortest_period_us(),
            }}))).collect::<serde_json::Map<_, _>>(),
        });
        let request = json!({
            "source": "keyboard", "detected_ns": self.detected_ns(), "configured_input": "Ctrl+R",
            "decision": "accepted", "decision_timestamp_ns": self.detected_ns() + 1,
            "rejection_reason": null, "boundary_committed_ns": self.detected_ns() + 2,
            "event_id": path, "capture_acquisition_index": 1, "configuration_revision": 0,
            "recording_capacity": 2, "outstanding_segments": 1,
        });
        let line = |name: &str, body: Value| {
            let mut line = json!({
                "event": name, "event_version": cam_recorder_events::Event::VERSION,
                "monotonic_ns": 1, "acquisition_index": 1, "configuration_revision": 0,
            });
            let body = body.as_object().unwrap().clone();
            line.as_object_mut().unwrap().extend(body);
            format!("{line}\n")
        };
        line("hardware-configuration", hardware) + &line("request", request)
    }

    fn detected_ns(&self) -> u64 {
        START_NS + u64::from(self.shade)
    }

    fn ids(&self) -> Vec<String> {
        self.cameras
            .iter()
            .map(|camera| camera.id.clone())
            .collect()
    }

    pub fn write(&self, path: &Path) {
        let frames = self.cameras[0].frames.len() as u64;
        let losses: Vec<_> = self.losses();
        let file = H5File::create(path).unwrap();
        let video = file.create_group("Video").unwrap();
        video.text("source", "cam-recorder");
        video.number("cam_recorder_schema_version", 4_i64);

        let recording = video.create_group("recording").unwrap();
        recording.text("completion_state", self.completion_state);
        recording.number("trigger_timestamp_ns", START_NS as i64);
        recording.boolean("valid", losses.is_empty());
        recording.boolean("capture_complete", true);
        recording.text("failure_cause", "");
        let texts: Vec<_> = losses.iter().map(|(text, _)| text.as_str()).collect();
        recording.texts("losses", &texts);
        let texts: Vec<_> = losses.iter().map(|(_, entry)| entry.to_string()).collect();
        recording.texts(
            "evidence",
            &texts.iter().map(String::as_str).collect::<Vec<_>>(),
        );

        let configuration = recording.create_group("configuration").unwrap();
        configuration.number("fps", RATE_HZ);
        configuration.number("pre_trigger_frames", self.pre as i64);
        configuration.number("post_trigger_frames", (frames - self.pre) as i64);
        if self.configured {
            configuration.text("resolved_configuration_json", &self.configuration());
        }

        let rejected = recording.create_group("rejected_triggers").unwrap();
        rejected.number("omitted_count", 0_i64);
        rejected.text("limit", "");
        rejected.column::<i64>("timestamp_ns", &[]);
        rejected.column::<i64>("decision_timestamp_ns", &[]);
        rejected.column::<HBool>("acknowledgement_route_startup_validated", &[]);
        rejected.dictionary("configured_input", [].into_iter());
        rejected.dictionary("acknowledgement_route_startup_json", [].into_iter());
        rejected.texts("reason", &[]);
        rejected.texts("source", &[]);

        let trigger = recording.create_group("recording_trigger").unwrap();
        trigger.text("event_id", path.to_str().unwrap());
        for (name, text) in [
            ("decision", "accepted"),
            ("request_source", "keyboard"),
            ("configured_input", "Ctrl+R"),
            ("acknowledgement_route_startup_json", "{}"),
            ("acknowledgement_failure", ""),
        ] {
            trigger.text(name, text);
        }
        trigger.boolean("acknowledgement_route_startup_validated", true);
        for (time_ns, name) in (self.detected_ns() as i64..).zip([
            "request_detected_ns",
            "decision_timestamp_ns",
            "boundary_committed_ns",
            "acknowledgement_high_started_ns",
            "acknowledgement_high_completed_ns",
            "acknowledgement_low_started_ns",
            "acknowledgement_low_completed_ns",
        ]) {
            trigger.number(name, time_ns);
        }
        let ids = self.ids();
        let ids: Vec<_> = ids.iter().map(String::as_str).collect();
        trigger.texts("boundary_camera_id", &ids);
        let boundary = |camera: &Camera| camera.first_id + self.pre - 1 + self.boundary_error;
        let boundaries: Vec<_> = self.cameras.iter().map(boundary).collect();
        trigger.column("boundary_frame_id", &boundaries);

        for camera in &self.cameras {
            self.write_camera(&video, camera);
        }
        file.close().unwrap();
    }

    fn configuration(&self) -> String {
        let cameras = self.cameras.iter().map(|camera| {
            let settings = json!({
                "hardware_id": camera.id,
                "orientation_degrees": camera.orientation,
                "roi": [0, 0, camera.width, camera.height],
                "exposure_time_us": camera.exposure_us,
            });
            (format!("camera{}", camera.slot), settings)
        });
        let mut session: serde_json::Map<_, _> = cameras.collect();
        session.insert("schema_version".into(), json!(2));
        session.insert("hardware".into(), json!({ "frame_rate_hz": RATE_HZ }));
        let post = self.cameras[0].frames.len() as u64 - self.pre;
        let window = json!({ "pre_trigger_frames": self.pre, "post_trigger_frames": post });
        session.insert("recording".into(), window);
        Value::Object(session).to_string()
    }

    fn loss_source(&self) -> &'static str {
        match self.clock {
            "gentl-buffer-acquisition" => "cxp_framegrabber",
            _ => "framegrabber_sdk",
        }
    }

    fn losses(&self) -> Vec<(String, Value)> {
        let mut losses = Vec::new();
        let source = self.loss_source();
        for camera in &self.cameras {
            let frames = camera.frames.iter().enumerate();
            for (index, frame) in frames.filter(|(_, frame)| frame.is_lost) {
                let id = &camera.id;
                let frame_id = (!frame.has_no_id).then(|| camera.first_id + index as u64);
                let entry = json!({
                    "kind": "dropped_frame", "source": source, "camera_id": id,
                    "expected_position": index, "frame_id": frame_id,
                    "reported_by_transport": true,
                });
                let known = frame_id.map_or(String::new(), |id| format!("frame_id={id}; "));
                let text = format!(
                    "kind=dropped_frame; source={source}; camera={id}; \
                     expected_position={index}; {known}reported_by_transport=True"
                );
                losses.push((text, entry));
            }
        }
        losses
    }

    fn write_camera(&self, video: &H5Group, camera: &Camera) {
        let group = video
            .create_group(&format!("Camera_{}", camera.slot))
            .unwrap();
        group.text("id", &camera.id);
        let stored: Vec<_> = (0..camera.frames.len())
            .filter(|&index| !camera.frames[index].is_lost)
            .collect();
        if camera.bits == 8 {
            self.write_images(&group, camera, &stored, |sample| sample as u8);
        } else {
            self.write_images(&group, camera, &stored, |sample| sample);
        }

        let settings = group.create_group("settings").unwrap();
        let (width, height) = (camera.width as i64, camera.height as i64);
        settings
            .set_attr_array_numeric("roi", &[0, 0, width, height])
            .unwrap();
        settings
            .set_attr_array_numeric("image_shape", &[height, width])
            .unwrap();
        settings.text("pixel_format", &format!("Mono{}", camera.bits));
        settings.number("bit_depth", i64::from(camera.bits));
        let exposure_us = camera.stored_exposure_us.unwrap_or(camera.exposure_us);
        settings.number("exposure_time_us", exposure_us);
        for name in ["gain_db", "black_level", "gamma"] {
            settings.number(name, 1.0_f64);
        }
        settings.boolean("reverse_horizontal", false);
        settings.boolean("reverse_vertical", false);

        let timing = group.create_group("timing").unwrap();
        timing.text("clock_source", self.clock);
        timing.number("configured_rate_hz", RATE_HZ);
        timing.number("observed_frames", camera.frames.len() as i64);
        for name in ["frame_id_gaps", "nonmonotonic_timestamps", "stall_count"] {
            timing.number(name, 0_i64);
        }
        // The recorder writes numbers as text that HDF5 cannot hold.
        match i64::try_from(self.drift_ns) {
            Ok(drift_ns) => timing.number("drift_ns", drift_ns),
            Err(_) => timing.text("drift_ns", &self.drift_ns.to_string()),
        }
        timing.number("longest_interval_ns", PERIOD_NS as i64);
        timing.number("interval_stddev_ns", 0.0_f64);
        timing.number("drift_ppm", camera.drift_ppm);
        timing.boolean("sustained_drift", camera.drift_ppm != 0.0);
        for (name, rate_hz) in ["observed", "receive", "segment"]
            .iter()
            .zip(camera.rates_hz.into_iter().flatten())
        {
            timing.number(&format!("{name}_rate_hz"), rate_hz);
        }

        let count = camera.frames.len();
        let accounting = group.create_group("accounting").unwrap();
        accounting.text("source", self.loss_source());
        let lost = (count - stored.len()) as i64;
        for (name, value) in [
            ("accepted_frames", stored.len() as i64),
            ("transport_events", lost),
            ("camera_dropped_frame_count", lost),
            ("camera_frame_corrupt_count", 0),
            ("incomplete_frame_count", 0),
            ("expected_input_pulses", count as i64),
            ("generated_camera_triggers", count as i64),
            ("trigger_count_tolerance", 0),
        ] {
            accounting.number(name, value);
        }

        let seen = group.create_group("observations").unwrap();
        let times: Vec<_> = camera
            .frames
            .iter()
            .map(|frame| camera.time_ns(frame))
            .collect();
        let received: Vec<_> = times.iter().map(|&time| time as i64).collect();
        let ids: Vec<_> = (camera.first_id..)
            .zip(&camera.frames)
            .map(|(id, frame)| id + frame.id_error)
            .collect();
        let id_source = match self.clock {
            "gentl-buffer-acquisition" => "gentl-delivery-counter",
            _ => "sdk-dma-number",
        };
        let write_ids = |group: &H5Group, ids: &[u64]| {
            let (column, bytes) = (group.column("frame_id", ids), id_source.into());
            let id_type = text_type(id_source.len());
            column.set_attr_typed("source", id_type, bytes).unwrap();
        };
        let has_id: Vec<_> = camera.frames.iter().map(|frame| !frame.has_no_id).collect();
        let seen_ids = ids.iter().zip(&has_id);
        let seen_ids: Vec<_> = seen_ids
            .map(|(&id, &has_id)| if has_id { id } else { 0 })
            .collect();
        write_ids(&seen, &seen_ids);
        let observed = received.iter().zip(&camera.frames);
        let observed: Vec<_> = observed
            .map(|(time, frame)| time + frame.host_error_ns)
            .collect();
        seen.column("timestamp_ns", &observed);
        seen.column("received_timestamp_ns", &received);
        let stored_times = camera.frames.iter().zip(&times);
        let stored_times: Vec<_> = stored_times
            .map(|(frame, time)| time ^ frame.flipped_bits)
            .collect();
        seen.column("device_timestamp_ns", &stored_times);
        seen.column("raw_ticks", &times);
        let has_id: Vec<_> = has_id.into_iter().map(HBool::from).collect();
        seen.column("frame_id_available", &has_id);
        for name in ["device_timestamp_available", "raw_ticks_available"] {
            seen.column(name, &vec![HBool::from(true); count]);
        }
        seen.column("tick_frequency_hz", &vec![1e9_f64; count]);
        let status = |frame: &Frame| if frame.is_lost { "dropped" } else { "accepted" };
        seen.dictionary("status", camera.frames.iter().map(status));
        for (name, value) in [
            ("source", self.loss_source()),
            ("clock_source", "host-monotonic"),
            ("device_clock_source", self.clock),
            ("device_clock_reason", ""),
        ] {
            seen.dictionary(name, camera.frames.iter().map(|_| value));
        }
        write_ids(
            &group,
            &stored.iter().map(|&frame| ids[frame]).collect::<Vec<_>>(),
        );
        let of_images: Vec<_> = stored.iter().map(|&frame| received[frame]).collect();
        group.column("timestamp_ns", &of_images);
    }

    fn write_images<T: H5Type>(
        &self,
        group: &H5Group,
        camera: &Camera,
        stored: &[usize],
        convert: impl Fn(u16) -> T,
    ) {
        let (width, height) = (camera.width as u64, camera.height as u64);
        let rows = match camera.images_per_chunk {
            1 => height.min(256),
            _ => height,
        };
        let images = group
            .new_dataset::<T>()
            .shape([stored.len() as u64, height, width])
            .chunk(&[camera.images_per_chunk as u64, rows, width])
            .filter_pipeline(checksums())
            .create("images")
            .unwrap();
        let samples: Vec<_> = stored
            .iter()
            .flat_map(|&frame| camera.samples(self.shade, frame))
            .map(convert)
            .collect();
        images.write_raw(&samples).unwrap();
    }
}

/// The recorder also compresses, but changing the samples is easier without.
fn checksums() -> FilterPipeline {
    let checksum = Filter {
        id: 3,
        flags: 0,
        cd_values: Vec::new(),
        name: None,
    };
    FilterPipeline {
        filters: vec![checksum],
    }
}

fn text_type(bytes: usize) -> DatatypeMessage {
    DatatypeMessage::FixedString {
        size: bytes as u32,
        padding: 1,
        charset: 1,
    }
}

trait Write {
    fn text(&self, name: &str, value: &str);
    fn number<T: H5Type>(&self, name: &str, value: T);
    fn boolean(&self, name: &str, value: bool);
    fn column<T: H5Type>(&self, name: &str, values: &[T]) -> H5Dataset;
    fn texts(&self, name: &str, values: &[&str]);
    fn dictionary<'a>(&self, name: &str, values: impl Iterator<Item = &'a str>);
}

impl Write for H5Group {
    fn text(&self, name: &str, value: &str) {
        let mut bytes = value.as_bytes().to_vec();
        bytes.resize(value.len().max(1), 0);
        self.set_attr_typed(name, text_type(bytes.len()), bytes)
            .unwrap();
    }

    fn number<T: H5Type>(&self, name: &str, value: T) {
        self.set_attr_numeric(name, &value).unwrap();
    }

    fn boolean(&self, name: &str, value: bool) {
        self.number(name, HBool::from(value));
    }

    fn column<T: H5Type>(&self, name: &str, values: &[T]) -> H5Dataset {
        let dataset = self.new_dataset::<T>().shape([values.len() as u64]);
        let dataset = dataset.create(name).unwrap();
        dataset.write_raw(values).unwrap();
        dataset
    }

    fn texts(&self, name: &str, values: &[&str]) {
        let size = values
            .iter()
            .map(|value| value.len())
            .max()
            .unwrap_or(0)
            .max(1);
        let mut bytes = Vec::new();
        for (row, value) in values.iter().enumerate() {
            bytes.extend(value.as_bytes());
            bytes.resize((row + 1) * size, 0);
        }
        let column = self.new_dataset::<u8>().datatype(text_type(size));
        let column = column.shape([values.len() as u64]).create(name).unwrap();
        column.write_raw_bytes(&bytes).unwrap();
    }

    fn dictionary<'a>(&self, name: &str, values: impl Iterator<Item = &'a str>) {
        let mut entries: Vec<&str> = Vec::new();
        let mut index = |value| {
            let known = entries.iter().position(|entry| *entry == value);
            known.unwrap_or_else(|| {
                entries.push(value);
                entries.len() - 1
            }) as u32
        };
        let indices: Vec<_> = values.map(&mut index).collect();
        self.column(name, &indices);
        let mut packed = Vec::new();
        for entry in entries {
            packed.extend((entry.len() as u32).to_le_bytes());
            packed.extend(entry.as_bytes());
        }
        self.column(&format!("{name}_dictionary"), &packed);
    }
}
