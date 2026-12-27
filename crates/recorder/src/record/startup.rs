//! Facts shared by the first revision, the log and the recording files.

use super::connected::{Result, hardware, resources};
use crate::{HardwareFindings, RecordError, RecordProblem, required_comparisons};
use cam_recorder_budget::{Available, Budget, ThisMachine, file_size_limit, slot_layout};
use cam_recorder_camera_protocol::{CameraFacts, CameraLimits, Opened};
use cam_recorder_config::{AppliedSession, LoadedSession};
use cam_recorder_events::{
    AcknowledgementRoute, Capacity, EventBody, FrontGpio, HardwareConfiguration, Machine,
    ResourcePreflight, RouteDetails, Startup,
};
use cam_recorder_images::ImagePool;
use cam_recorder_model::{CameraName, RunId};
use cam_recorder_output::{RunDirectory, check_output};
use cam_recorder_session::{Limits, Plan, Revision};
use serde_json::json;
use std::{fs, io::Read, num::NonZeroUsize, thread};

pub(super) struct Space {
    budget: Budget,
    available: Available,
    pub preview_warning: Option<String>,
    pub player_warning: Option<String>,
}

impl Space {
    pub fn check(loaded: &LoadedSession, found: HardwareFindings) -> Result<Self> {
        let settings = loaded.session.settings();
        let mut reasons = Vec::new();
        for item in &found.comparisons {
            if !item.passed {
                reasons.push(item.note.clone().unwrap_or_else(|| {
                    format!(
                        "{} requested {}, available {}",
                        item.name, item.expected, item.actual
                    )
                }));
            }
        }
        if reasons.is_empty() {
            for name in required_comparisons(settings) {
                if !found.comparisons.iter().any(|item| item.name == name) {
                    reasons.push(format!("no comparison for {name}"));
                }
            }
        }
        if !reasons.is_empty() {
            return Err(hardware(reasons.join("; ")));
        }
        let directory = loaded.session.directory();
        let mut budget = Budget::new(settings, &found.buffer_counts).map_err(resources)?;
        if let Some(shortage) = file_size_limit().and_then(|limit| budget.file_size_shortage(limit))
        {
            return Err(resources(shortage));
        }
        let access = check_output(directory).map_err(resources)?;
        let available = Available::measure(&ThisMachine, &access.probed).map_err(resources)?;
        let (preview_warning, player_warning) = budget.fit_web(
            available.memory_bytes,
            cam_recorder_preview::memory_headroom,
        );
        budget.require(&available, directory).map_err(resources)?;
        Ok(Self {
            budget,
            available,
            preview_warning,
            player_warning,
        })
    }

    pub fn player_enabled(&self) -> bool {
        self.budget.player_bytes != 0
    }

    pub fn allocate(self, loaded: &LoadedSession) -> Result<ImagePool> {
        let layout = slot_layout(loaded.session.settings()).map_err(resources)?;
        let slots = self.budget.pool_slots().map_err(resources)?;
        ImagePool::allocate(layout, slots, self.available.memory_bytes).map_err(resources)
    }

    pub fn event(&self) -> EventBody {
        // The memory and disk totals fit the measured space, so their parts fit too.
        let budget = &self.budget;
        EventBody::ResourcePreflight(ResourcePreflight {
            payload_bytes: budget.completed_segment_bytes as u64,
            live_pre_trigger_bytes: budget.live_pre_trigger_bytes as u64,
            overlap_bytes: budget.capture_working_bytes as u64,
            acquisition_buffer_bytes: budget.acquisition_buffer_bytes as u64,
            writer_overhead_bytes: budget.writer_overhead_bytes as u64,
            preview_worker_bytes: Some(budget.preview_worker_bytes as u64),
            preview_worker_cpu_percent: Some(budget.preview_worker_cpu_percent),
            player_bytes: Some(budget.player_bytes as u64),
            safety_margin_bytes: budget.safety_margin_bytes as u64,
            peak_memory_bytes: budget.peak_memory_bytes as u64,
            disk_artifact_bytes: budget.disk_artifact_bytes as u64,
            disk_total_bytes: budget.disk_total_bytes as u64,
        })
    }
}

fn camera_facts(opened: &Opened, name: CameraName) -> Result<&CameraFacts> {
    opened
        .cameras
        .get(&name)
        .ok_or_else(|| hardware(format!("{name} did not open")))
}

/// A search only has the exact rate for settings the camera already has.
pub(super) fn read_back(
    loaded: &LoadedSession,
    opened: &Opened,
    pool: &ImagePool,
) -> Result<AppliedSession> {
    let applied = loaded.session.applied(&opened.applied).map_err(hardware)?;
    let settings = applied.settings();
    if let Some(error) = settings.timing_errors().first() {
        return Err(hardware(error));
    }
    if pool.layout() != &slot_layout(settings).map_err(resources)? {
        return Err(hardware(
            "the open cameras have a different image size or pixel format",
        ));
    }
    for (&name, camera) in &settings.cameras {
        let facts = camera_facts(opened, name)?;
        CameraLimits {
            sensor_hz: facts.highest_acquisition_rate_hz,
            link_hz: facts.highest_transfer_rate_hz,
            exposure_us: camera.settings.exposure_time_us,
            readout_us: facts.sensor_readout_us,
        }
        .check(name, settings.hardware.frame_rate_hz)
        .map_err(hardware)?;
    }
    Ok(applied)
}

pub(super) struct Saved {
    pub(super) run: RunDirectory,
    pub(super) plan: Plan,
    pub(super) events: Vec<EventBody>,
    pub(super) facts: Facts,
}

/// Recovery keeps the paths, settings and identity of the original run.
pub(super) struct Facts {
    startup: Startup,
}

pub(super) fn save(
    mut run: RunDirectory,
    loaded: LoadedSession,
    opened: Opened,
    applied: AppliedSession,
) -> Result<Saved> {
    let mut random = [0; 16];
    fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut random))
        .map_err(resources)?;
    let run_id = RunId::from_bytes(random);
    let saved = run
        .save_settings(0, applied.effective_toml())
        .map_err(resources)?;
    run.check_location().map_err(resources)?;
    let settings = applied.settings();
    let recording = &settings.recording;
    let startup = Startup {
        configuration_path: loaded.path.display().to_string(),
        run_directory: run.path().display().to_string(),
        run_id: run_id.to_string(),
        filename_template: recording.filename.as_str().into(),
        configuration_sha256: applied.sha256().into(),
        effective_configuration_path: saved.path.display().to_string(),
        camera_count: settings.cameras.len() as u64,
        capacity: Capacity {
            recording_capacity: recording
                .recording_capacity
                .try_into()
                .expect("positive capacity"),
            outstanding_segments: 0,
        },
        frame_rate_hz: Some(settings.hardware.frame_rate_hz),
        pre_trigger_frames: recording.window.pre_trigger_frames().into(),
        post_trigger_frames: recording.window.post_trigger_frames().into(),
        keyboard_binding: recording
            .keyboard_enabled
            .then(|| recording.keyboard_binding.as_str().into()),
        front_gpio_enabled: recording.front_gpio_enabled,
        resolved_configuration: serde_json::from_str(applied.canonical_json())
            .map_err(resources)?,
        requested_configuration: serde_json::from_str(loaded.session.canonical_json())
            .map_err(resources)?,
        requested_configuration_sha256: loaded.session.sha256().into(),
        machine: Machine {
            node: fs::read_to_string("/proc/sys/kernel/hostname")
                .unwrap_or_default()
                .trim()
                .into(),
            platform: std::env::consts::OS.into(),
            cpu_count: thread::available_parallelism()
                .ok()
                .map(|count| count.get() as u64),
        },
    };
    let facts = Facts { startup };
    let (route, events) = facts.events(&applied, &opened, facts.startup.capacity)?;
    let processors = thread::available_parallelism().map_or(1, NonZeroUsize::get);
    let writer_threads = writer_threads(processors, recording.writer_workers);
    let revision = Revision::new(0, loaded.session, applied)
        .map_err(|error| RecordError::new(RecordProblem::Configuration, error.to_string()))?;
    let plan = Plan {
        revision,
        run_id,
        opened,
        route,
        writer_threads,
        // Even with no writer left the disk can still be blocking a reservation.
        limits: Limits {
            files: std::time::Duration::from_secs(2),
            ..Limits::default()
        },
    };
    Ok(Saved {
        run,
        plan,
        events,
        facts,
    })
}

impl Facts {
    /// Build these after `read_back`. Announce them only once the session has
    /// accepted the new camera process, readback and acknowledgement route.
    pub(super) fn replacement(
        &self,
        applied: &AppliedSession,
        opened: &Opened,
        capacity: Capacity,
    ) -> Result<(AcknowledgementRoute, Vec<EventBody>)> {
        if applied.sha256() != self.startup.configuration_sha256
            || capacity.recording_capacity != self.startup.capacity.recording_capacity
        {
            return Err(hardware("the recording settings changed during recovery"));
        }
        self.events(applied, opened, capacity)
    }

    fn events(
        &self,
        applied: &AppliedSession,
        opened: &Opened,
        capacity: Capacity,
    ) -> Result<(AcknowledgementRoute, Vec<EventBody>)> {
        let mut startup = self.startup.clone();
        startup.capacity = capacity;
        // These are the conditions of a successful Opened reply from the driver.
        let gpio = FrontGpio {
            signal_mode: "single-ended".into(),
            input_bias: "pull-up".into(),
            output_inversion: "not-inverted".into(),
            front_gpi1_high: true,
            front_gpo1_source: "GND".into(),
        };
        let route = AcknowledgementRoute {
            validated: true,
            details: RouteDetails {
                adapter: opened.board.model.clone(),
                gpio: gpio.clone(),
            },
        };
        let events = vec![
            EventBody::FrontGpioStartup(gpio),
            EventBody::Startup(Box::new(startup)),
            EventBody::HardwareConfiguration(configuration(applied, opened)?),
            EventBody::AcknowledgementStartup(route.clone()),
        ];
        Ok((route, events))
    }
}

/// For each recording that is written. All together leave half of the processors to the
/// threads that receive images, and more than eight hardly make a disk faster.
fn writer_threads(processors: usize, writers: u64) -> NonZeroUsize {
    let writers = usize::try_from(writers).unwrap_or(usize::MAX).max(1);
    NonZeroUsize::new((processors / 2).min(8) / writers).unwrap_or(NonZeroUsize::MIN)
}

fn configuration(applied: &AppliedSession, opened: &Opened) -> Result<HardwareConfiguration> {
    let board = &opened.board;
    let mut configuration = HardwareConfiguration {
        board: serde_json::Map::from_iter([
            ("serial".into(), json!(board.serial)),
            ("model".into(), json!(board.model)),
            ("applet".into(), json!(board.applet)),
            ("sdk_version".into(), json!(board.sdk_version)),
        ]),
        camera_ids: Vec::new(),
        ports: Default::default(),
        grab_strategy: "every-image".into(),
        cameras: Default::default(),
    };
    for (&name, camera) in &applied.settings().cameras {
        let id = &camera.hardware_id;
        let facts = camera_facts(opened, name)?;
        let settings = &camera.settings;
        configuration.camera_ids.push(id.clone());
        configuration
            .ports
            .insert(id.clone(), json!(facts.connector));
        configuration.cameras.insert(id.clone(), json!({
            "camera": {
                "model": facts.model, "roi": settings.readout_region.to_array(),
                "pixel_format": applied.settings().pixel_format.name(),
                "exposure_us": settings.exposure_time_us, "gain": settings.gain_db,
                "black_level": settings.black_level, "gamma": settings.gamma,
                "reverse_x": settings.reverse_horizontal, "reverse_y": settings.reverse_vertical,
                "sensor_readout_time_us": facts.sensor_readout_us,
                "maximum_acquisition_rate_hz": facts.highest_acquisition_rate_hz,
                "maximum_transfer_rate_hz": facts.highest_transfer_rate_hz,
                "link": facts.link.as_ref().ok(),
            },
            "channel": facts.channel, "allocated_buffer_count": facts.driver_buffers,
            "generator": name == opened.generator,
        }));
    }
    Ok(configuration)
}

#[cfg(test)]
mod tests {
    use super::writer_threads;

    #[test]
    fn writers_share_at_most_half_of_the_processors() {
        for (processors, writers, expected) in [
            (28, 1, 8),
            (28, 2, 4),
            (28, 3, 2),
            (8, 1, 4),
            (8, 4, 1),
            (1, 1, 1),
            (28, u64::MAX, 1),
        ] {
            let threads = writer_threads(processors, writers).get();
            assert_eq!(
                threads, expected,
                "{processors} processors, {writers} writers"
            );
        }
    }
}
