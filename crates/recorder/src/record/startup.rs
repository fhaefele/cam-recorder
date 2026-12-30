//! Facts shared by each revision, the log and the recording files.

use super::connected::{Result, hardware, resources};
use crate::{HardwareFindings, RecordError, RecordProblem, required_comparisons};
use cam_recorder_budget::{Available, Budget, ThisMachine, file_size_limit, slot_layout};
use cam_recorder_camera_protocol::{CameraFacts, Opened, board_serial};
use cam_recorder_config::{AppliedSession, LoadedSession, RequestedSession};
use cam_recorder_events::{
    AcknowledgementRoute, Capacity, ConfigurationApplied, EventBody, FrontGpio,
    HardwareConfiguration, Machine, ResourcePreflight, RouteDetails, Startup, TuningRoiContext,
};
use cam_recorder_images::ImagePool;
use cam_recorder_model::{CameraName, RunId};
use cam_recorder_output::{RunDirectory, check_output};
use cam_recorder_session::{Limits, Plan, Revision, Snapshot};
use serde_json::json;
use std::{fs, io::Read, num::NonZeroUsize, path::Path, thread};

pub(super) struct Space {
    budget: Budget,
    pub preview_warning: Option<String>,
    pub player_warning: Option<String>,
}

impl Space {
    /// Only spend spare memory during the search. If the full request does
    /// not fit comfortably, leave allocation until after normal preflight.
    /// No filesystem probe or change to camera settings happens here.
    pub fn reserve_early(loaded: &LoadedSession) -> Result<Option<ImagePool>> {
        let settings = loaded.session.settings();
        // Preview accounts for the process address limit separately from
        // physical memory. Under a limit, keep that check before mapping a
        // pool so the same address range is never charged twice.
        if !matches!(cam_recorder_budget::address_space(), Ok(None)) {
            return Ok(None);
        }
        let counts = crate::check::requested_buffers(settings);
        let budget = Budget::new(settings, &counts).map_err(resources)?;
        let memory = Available::measure_memory(&ThisMachine).map_err(resources)?;
        if !budget.unknown_buffer_counts.is_empty()
            || budget.memory_shortage(memory / 2).is_some()
            || file_size_limit().is_some_and(|limit| budget.file_size_shortage(limit).is_some())
        {
            return Ok(None);
        }
        allocate(loaded, &budget, memory).map(Some)
    }

    pub fn check_inventory(loaded: &LoadedSession, found: HardwareFindings) -> Result<Budget> {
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
        Budget::new(settings, &found.buffer_counts).map_err(resources)
    }

    pub fn check(
        loaded: &LoadedSession,
        mut budget: Budget,
        pool: Option<ImagePool>,
    ) -> Result<(Self, ImagePool)> {
        let directory = loaded.session.directory();
        if let Some(shortage) = file_size_limit().and_then(|limit| budget.file_size_shortage(limit))
        {
            return Err(resources(shortage));
        }
        let access = check_output(directory).map_err(resources)?;
        // Measure again after the survey. Only credit pages that the
        // recorder has actually reserved and kept resident.
        let available = match &pool {
            Some(pool) => Available::measure_as_if_freed(&ThisMachine, &access.probed, pool),
            None => Available::measure(&ThisMachine, &access.probed),
        }
        .map_err(resources)?;
        let (preview_warning, player_warning) = budget.fit_web(
            available.memory_bytes,
            cam_recorder_preview::memory_headroom,
        );
        budget.require(&available, directory).map_err(resources)?;
        let pool = match pool {
            Some(pool) => pool,
            None => allocate(loaded, &budget, available.memory_bytes)?,
        };
        Ok((
            Self {
                budget,
                preview_warning,
                player_warning,
            },
            pool,
        ))
    }

    pub fn player_enabled(&self) -> bool {
        self.budget.player_bytes != 0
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

fn allocate(loaded: &LoadedSession, budget: &Budget, memory: u64) -> Result<ImagePool> {
    let layout = slot_layout(loaded.session.settings()).map_err(resources)?;
    let slots = budget.pool_slots().map_err(resources)?;
    ImagePool::allocate(layout, slots, memory).map_err(resources)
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
    let applied = checked_readback(&loaded.session, opened)?;
    if pool.layout() != &slot_layout(applied.settings()).map_err(resources)? {
        return Err(hardware(
            "the open cameras have a different image size or pixel format",
        ));
    }
    Ok(applied)
}

pub(super) fn checked_readback(
    requested: &RequestedSession,
    opened: &Opened,
) -> Result<AppliedSession> {
    let applied = requested.applied(&opened.applied).map_err(hardware)?;
    let settings = applied.settings();
    if let Some(error) = settings.timing_errors().first() {
        return Err(hardware(error));
    }
    if board_serial(&settings.hardware.board_serial) != opened.board.serial
        || opened.cameras.len() != settings.cameras.len()
        || !settings.cameras.contains_key(&opened.generator)
    {
        return Err(hardware(
            "the open board or camera group differs from the request",
        ));
    }
    for (&name, camera) in &settings.cameras {
        let facts = camera_facts(opened, name)?;
        if facts.serial != camera.hardware_id {
            return Err(hardware(format!("{name} is not the requested camera")));
        }
        facts
            .limits(camera.settings.exposure_time_us)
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

/// The facts that recovery must reproduce for the current revision.
pub(super) struct Facts {
    startup: Startup,
    number: u32,
    applied: AppliedSession,
}

/// Keep these together until a successful start confirms the settings.
pub(super) struct Candidate {
    pub(super) facts: Facts,
    pub(super) revision: Revision,
    pub(super) route: AcknowledgementRoute,
    pub(super) events: Vec<EventBody>,
}

/// Read only at initial startup. Later revisions inherit the same values.
struct Run {
    configuration_path: String,
    run_directory: String,
    run_id: String,
    machine: Machine,
    writer_helpers_per_worker: Option<u64>,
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
    let recording = &applied.settings().recording;
    let available = thread::available_parallelism().ok();
    let writer_threads = writer_threads(
        available.map_or(1, NonZeroUsize::get),
        recording.writer_workers,
    );
    let origin = Run {
        writer_helpers_per_worker: Some(writer_threads.get() as u64),
        configuration_path: loaded.path.display().to_string(),
        run_directory: run.path().display().to_string(),
        run_id: run_id.to_string(),
        machine: Machine {
            node: fs::read_to_string("/proc/sys/kernel/hostname")
                .unwrap_or_default()
                .trim()
                .into(),
            platform: std::env::consts::OS.into(),
            cpu_count: available.map(|count| count.get() as u64),
        },
    };
    let capacity = Capacity {
        recording_capacity: recording
            .recording_capacity
            .try_into()
            .expect("positive capacity"),
        outstanding_segments: 0,
    };
    let Candidate {
        facts,
        revision,
        route,
        events,
    } = origin.prepare(
        loaded.session,
        applied,
        saved.revision,
        &saved.path,
        &opened,
        capacity,
    )?;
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

impl Run {
    fn prepare(
        self,
        requested: RequestedSession,
        applied: AppliedSession,
        number: u32,
        path: &Path,
        opened: &Opened,
        capacity: Capacity,
    ) -> Result<Candidate> {
        if checked_readback(&requested, opened)? != applied {
            return Err(hardware(
                "the applied settings differ from the camera readback",
            ));
        }
        let settings = applied.settings();
        let recording = &settings.recording;
        if capacity.recording_capacity.get() != recording.recording_capacity {
            return Err(resources("the recording capacity changed"));
        }
        if capacity.outstanding_segments != 0 {
            return Err(resources(
                "the recording slots must be drained before changing settings",
            ));
        }
        let startup = Startup {
            configuration_path: self.configuration_path,
            run_directory: self.run_directory,
            run_id: self.run_id,
            machine: self.machine,
            filename_template: recording.filename.as_str().into(),
            configuration_sha256: applied.sha256().into(),
            effective_configuration_path: path.display().to_string(),
            camera_count: settings.cameras.len() as u64,
            writer_helpers_per_worker: self.writer_helpers_per_worker,
            capacity,
            frame_rate_hz: Some(settings.hardware.frame_rate_hz),
            pre_trigger_frames: recording.window.pre_trigger_frames().into(),
            post_trigger_frames: recording.window.post_trigger_frames().into(),
            keyboard_binding: recording
                .keyboard_enabled
                .then(|| recording.keyboard_binding.as_str().into()),
            front_gpio_enabled: recording.front_gpio_enabled,
            resolved_configuration: serde_json::from_str(applied.canonical_json())
                .map_err(resources)?,
            requested_configuration: serde_json::from_str(requested.canonical_json())
                .map_err(resources)?,
            requested_configuration_sha256: requested.sha256().into(),
        };
        let revision = Revision::new(number.into(), requested, applied.clone())
            .map_err(|error| RecordError::new(RecordProblem::Configuration, error.to_string()))?;
        let facts = Facts {
            startup,
            number,
            applied,
        };
        let (route, events) = facts.events(opened, capacity)?;
        Ok(Candidate {
            facts,
            revision,
            route,
            events,
        })
    }
}

impl Facts {
    /// Prepare a verified tuning trial without changing the running revision.
    /// The caller checks the process, route and pool, then installs these facts
    /// and announces the events only after a successful start and commit.
    pub(super) fn candidate(
        &self,
        requested: RequestedSession,
        applied: AppliedSession,
        snapshot: &Snapshot,
        opened: &Opened,
        capacity: Capacity,
    ) -> Result<Candidate> {
        let current = &self.startup;
        let name = format!("effective-session-{:04}.toml", snapshot.revision);
        let expected = Path::new(&current.run_directory).join(name);
        if snapshot.revision <= self.number
            || snapshot.path.as_os_str() != expected.as_os_str()
            || snapshot.configuration_sha256 != applied.sha256()
        {
            return Err(resources(
                "the saved settings do not match the proposed revision",
            ));
        }
        if !self
            .applied
            .with_tuned_values(&requested.tuned_values())
            .is_ok_and(|tuned| tuned == requested)
        {
            return Err(RecordError::new(
                RecordProblem::Configuration,
                "the proposed session changes settings outside Camera Tuning",
            ));
        }
        let origin = Run {
            configuration_path: current.configuration_path.clone(),
            run_directory: current.run_directory.clone(),
            run_id: current.run_id.clone(),
            machine: current.machine.clone(),
            writer_helpers_per_worker: current.writer_helpers_per_worker,
        };
        let mut candidate = origin.prepare(
            requested,
            applied,
            snapshot.revision,
            &snapshot.path,
            opened,
            capacity,
        )?;
        let startup = &candidate.facts.startup;
        candidate.events.insert(
            0,
            EventBody::ConfigurationApplied(ConfigurationApplied {
                configuration_sha256: startup.configuration_sha256.clone(),
                resolved_configuration: startup.resolved_configuration.clone(),
                requested_configuration: startup.requested_configuration.clone(),
                snapshot: startup.effective_configuration_path.clone(),
            }),
        );
        Ok(candidate)
    }

    /// Full-sensor images are temporary. Retain the recording revision and
    /// its snapshot for restoration and any intervening recovery.
    pub(super) fn preview(
        &self,
        camera: CameraName,
        requested: &RequestedSession,
        applied: &AppliedSession,
        opened: &Opened,
    ) -> Result<(AcknowledgementRoute, Vec<EventBody>, Revision)> {
        let target = camera_facts(opened, camera)?;
        if checked_readback(requested, opened)? != *applied {
            return Err(hardware(
                "the temporary settings differ from the camera readback",
            ));
        }
        let mut allowed = self.applied.tuned_values();
        allowed.frame_rate_hz = requested.settings().hardware.frame_rate_hz;
        let selected = allowed
            .cameras
            .get_mut(&camera)
            .ok_or_else(|| hardware("the preview target is not in this session"))?;
        selected.readout_region = requested.tuned_values().cameras[&camera].readout_region;
        if !self
            .applied
            .with_tuned_values(&allowed)
            .is_ok_and(|session| session == *requested)
        {
            return Err(hardware(
                "the preview changes more than the selected region and frame rate",
            ));
        }
        let revision = Revision::new(self.number.into(), requested.clone(), applied.clone())
            .map_err(|error| RecordError::new(RecordProblem::Configuration, error.to_string()))?;
        let context = TuningRoiContext {
            camera_id: target.serial.clone(),
            temporary_configuration: serde_json::from_str(applied.canonical_json())
                .map_err(resources)?,
        };
        let (route, events) =
            opening_events(opened, applied, EventBody::TuningRoiContext(context))?;
        Ok((route, events, revision))
    }

    /// Build these after `read_back`. Announce them only once the session has
    /// accepted the new camera process, readback and acknowledgement route.
    pub(super) fn replacement(
        &self,
        applied: &AppliedSession,
        opened: &Opened,
        capacity: Capacity,
    ) -> Result<(AcknowledgementRoute, Vec<EventBody>)> {
        if applied != &self.applied
            || capacity.recording_capacity != self.startup.capacity.recording_capacity
        {
            return Err(hardware("the recording settings changed during recovery"));
        }
        self.events(opened, capacity)
    }

    fn events(
        &self,
        opened: &Opened,
        capacity: Capacity,
    ) -> Result<(AcknowledgementRoute, Vec<EventBody>)> {
        let mut startup = self.startup.clone();
        startup.capacity = capacity;
        opening_events(opened, &self.applied, EventBody::Startup(Box::new(startup)))
    }
}

fn opening_events(
    opened: &Opened,
    applied: &AppliedSession,
    context: EventBody,
) -> Result<(AcknowledgementRoute, Vec<EventBody>)> {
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
        context,
        EventBody::HardwareConfiguration(configuration(applied, opened)?),
        EventBody::AcknowledgementStartup(route.clone()),
    ];
    Ok((route, events))
}

/// A single writer uses at most six compression or verification helpers to
/// limit competition with image delivery. Concurrent writers keep their
/// shared budget of eight. In either case reserve half the processors for
/// other work, subject to the minimum of one helper per writer.
fn writer_threads(processors: usize, writers: u64) -> NonZeroUsize {
    let writers = usize::try_from(writers).unwrap_or(usize::MAX).max(1);
    let budget = if writers == 1 { 6 } else { 8 };
    NonZeroUsize::new((processors / 2).min(budget) / writers).unwrap_or(NonZeroUsize::MIN)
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
    use super::*;
    use cam_recorder_camera_protocol::BoardFacts;
    use cam_recorder_config::{CameraReadback, DeclaredSession, Readback};

    fn initial() -> (Facts, Opened) {
        let data = include_bytes!("../../../session-file/tests/data/session.toml");
        let requested = DeclaredSession::parse(data)
            .unwrap()
            .with_directory(Path::new("/recordings"))
            .unwrap();
        let settings = requested.settings();
        let mut opened = Opened {
            board: BoardFacts {
                serial: "board-7".into(),
                model: "synthetic".into(),
                applet: "synthetic".into(),
                sdk_version: "0".into(),
            },
            board_hz: None,
            generator: CameraName::Camera4,
            cameras: Default::default(),
            applied: Readback {
                frame_rate_hz: 125.0,
                pulse_width_us: 12.0,
                cameras: Default::default(),
            },
            warnings: Vec::new(),
        };
        for (channel, (&name, camera)) in (0u8..).zip(&settings.cameras) {
            opened.cameras.insert(
                name,
                CameraFacts {
                    serial: camera.hardware_id.clone(),
                    model: "synthetic".into(),
                    connector: channel + 1,
                    channel,
                    driver_buffers: 8,
                    sensor_readout_us: 300.0,
                    highest_acquisition_rate_hz: 250.0,
                    highest_transfer_rate_hz: 225.0,
                    link: Ok("simulated".into()),
                },
            );
            opened.applied.cameras.insert(
                camera.hardware_id.clone(),
                CameraReadback {
                    pixel_format: settings.pixel_format,
                    settings: camera.settings.clone(),
                },
            );
        }
        let run = Run {
            writer_helpers_per_worker: Some(2),
            configuration_path: "/session.toml".into(),
            run_directory: "/recordings/run".into(),
            run_id: RunId::from_bytes([7; 16]).to_string(),
            machine: Machine {
                node: "synthetic".into(),
                platform: "test".into(),
                cpu_count: Some(4),
            },
        };
        let capacity = Capacity {
            recording_capacity: settings.recording.recording_capacity.try_into().unwrap(),
            outstanding_segments: 0,
        };
        let applied = requested.applied(&opened.applied).unwrap();
        let first = run
            .prepare(
                requested,
                applied,
                0,
                Path::new("/recordings/run/effective-session.toml"),
                &opened,
                capacity,
            )
            .unwrap();
        assert_eq!(first.events.len(), 4);
        assert_eq!(first.facts.startup.writer_helpers_per_worker, Some(2));
        (first.facts, opened)
    }

    #[test]
    fn a_full_sensor_preview_keeps_the_recording_snapshot_and_uses_actual_readback() {
        let (current, original) = initial();
        let camera = CameraName::Camera1;
        let mut values = current.applied.tuned_values();
        values.cameras.get_mut(&camera).unwrap().readout_region = [0.0, 0.0, 1024.0, 768.0];
        values.frame_rate_hz = 30.0;
        let request = current.applied.with_tuned_values(&values).unwrap();
        let mut opened = original.clone();
        opened.applied.frame_rate_hz = 30.0;
        let readback = &mut opened.applied.cameras.get_mut("cam-left").unwrap().settings;
        readback.readout_region = request.settings().cameras[&camera].settings.readout_region;
        readback.gain_db = 6.0005;
        let applied = request.applied(&opened.applied).unwrap();
        let (route, events, _) = current
            .preview(camera, &request, &applied, &opened)
            .unwrap();
        let [
            EventBody::FrontGpioStartup(_),
            EventBody::TuningRoiContext(context),
            EventBody::HardwareConfiguration(hardware),
            EventBody::AcknowledgementStartup(ack),
        ] = events.as_slice()
        else {
            panic!("missing or out-of-order preview events")
        };
        assert_eq!(route, *ack);
        assert_eq!(context.camera_id, opened.cameras[&camera].serial);
        assert_eq!(
            context.temporary_configuration["camera1"]["gain_db"],
            6.0005
        );
        assert_eq!(
            hardware.cameras["cam-left"]["camera"]["roi"],
            json!([0, 0, 1024, 768])
        );
        assert!(
            current
                .preview(CameraName::Camera2, &request, &applied, &opened)
                .is_err()
        );
        assert!(
            current
                .preview(camera, &request, &current.applied, &opened)
                .is_err()
        );
        values.pre_trigger_frames += 1.0;
        let changed = current.applied.with_tuned_values(&values).unwrap();
        let altered = changed.applied(&opened.applied).unwrap();
        assert!(
            current
                .preview(camera, &changed, &altered, &opened)
                .is_err()
        );
        let capacity = current.startup.capacity;
        assert!(current.replacement(&applied, &opened, capacity).is_err());
        let (_, events) = current
            .replacement(&current.applied, &original, capacity)
            .unwrap();
        assert!(matches!(&events[1], EventBody::Startup(startup) if **startup == current.startup));
    }

    #[test]
    fn a_candidate_uses_the_saved_revision_without_changing_recovery() {
        let (current, mut opened) = initial();
        let mut values = current.applied.tuned_values();
        values.pre_trigger_frames = 0.0;
        values.post_trigger_frames = 3.0;
        values.frame_rate_hz = 100.0;
        let requested = current.applied.with_tuned_values(&values).unwrap();
        opened.applied.frame_rate_hz = 100.0;
        opened
            .applied
            .cameras
            .get_mut("cam-left")
            .unwrap()
            .settings
            .gain_db = 6.0005;
        let applied = requested.applied(&opened.applied).unwrap();
        assert_ne!(requested.sha256(), applied.sha256());
        // Earlier files can occupy the first two numbers.
        let snapshot = Snapshot {
            revision: 3,
            path: "/recordings/run/effective-session-0003.toml".into(),
            configuration_sha256: applied.sha256().into(),
        };
        let capacity = current.startup.capacity;
        let candidate = current
            .candidate(
                requested.clone(),
                applied.clone(),
                &snapshot,
                &opened,
                capacity,
            )
            .unwrap();
        let [
            EventBody::ConfigurationApplied(change),
            EventBody::FrontGpioStartup(_),
            EventBody::Startup(start),
            EventBody::HardwareConfiguration(hardware),
            EventBody::AcknowledgementStartup(route),
        ] = candidate.events.as_slice()
        else {
            panic!("missing or out-of-order startup events")
        };
        assert_eq!(candidate.facts.number, 3);
        assert_eq!(
            change.snapshot,
            "/recordings/run/effective-session-0003.toml"
        );
        assert_eq!(start.effective_configuration_path, change.snapshot);
        assert_eq!(
            start.requested_configuration,
            change.requested_configuration
        );
        assert_eq!(start.resolved_configuration, change.resolved_configuration);
        assert_eq!(start.configuration_sha256, change.configuration_sha256);
        assert_eq!(start.configuration_sha256, applied.sha256());
        assert_eq!(start.requested_configuration_sha256, requested.sha256());
        assert_eq!(start.run_id, current.startup.run_id);
        assert_eq!(start.run_directory, current.startup.run_directory);
        assert_eq!(start.machine, current.startup.machine);
        assert_eq!(start.configuration_path, current.startup.configuration_path);
        assert_eq!(start.frame_rate_hz, Some(100.0));
        assert_eq!(
            (start.pre_trigger_frames, start.post_trigger_frames),
            (0, 3)
        );
        assert_eq!(hardware.cameras["cam-left"]["camera"]["gain"], 6.0005);
        assert_eq!(route, &candidate.route);

        assert!(current.replacement(&applied, &opened, capacity).is_err());
        let (_, events) = candidate
            .facts
            .replacement(&applied, &opened, capacity)
            .unwrap();
        assert_eq!(events.as_slice(), &candidate.events[1..]);
        assert!(
            candidate
                .facts
                .candidate(requested, applied, &snapshot, &opened, capacity)
                .is_err()
        );
    }

    #[test]
    fn a_candidate_requires_matching_snapshot_readback_and_empty_slots() {
        let (current, mut opened) = initial();
        let applied = &current.applied;
        let requested = applied.with_tuned_values(&applied.tuned_values()).unwrap();
        let mut snapshot = Snapshot {
            revision: 1,
            path: "/recordings/run/effective-session-0001.toml".into(),
            configuration_sha256: applied.sha256().into(),
        };
        let capacity = current.startup.capacity;
        let prepare = |proof: &Snapshot, cameras: &Opened, slots| {
            current.candidate(requested.clone(), applied.clone(), proof, cameras, slots)
        };
        assert!(prepare(&snapshot, &opened, capacity).is_ok());
        let busy = Capacity {
            outstanding_segments: 1,
            ..capacity
        };
        assert!(prepare(&snapshot, &opened, busy).is_err());
        assert!(current.replacement(applied, &opened, busy).is_ok());
        snapshot.revision = 2;
        assert!(prepare(&snapshot, &opened, capacity).is_err());
        snapshot.revision = 1;
        snapshot.configuration_sha256.clear();
        assert!(prepare(&snapshot, &opened, capacity).is_err());
        let other = DeclaredSession::parse(include_bytes!(
            "../../../session-file/tests/data/session.toml"
        ))
        .unwrap()
        .with_directory(Path::new("/other"))
        .unwrap();
        let elsewhere = other.applied(&opened.applied).unwrap();
        snapshot.configuration_sha256 = elsewhere.sha256().into();
        assert!(
            current
                .candidate(other, elsewhere, &snapshot, &opened, capacity)
                .is_err()
        );
        snapshot.configuration_sha256 = applied.sha256().into();
        opened
            .applied
            .cameras
            .get_mut("cam-left")
            .unwrap()
            .settings
            .gain_db = 6.0005;
        assert!(prepare(&snapshot, &opened, capacity).is_err());
    }

    #[test]
    fn writers_share_at_most_half_of_the_processors() {
        for (processors, writers, expected) in [
            (28, 1, 6),
            (16, 1, 6),
            (12, 1, 6),
            (11, 1, 5),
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
