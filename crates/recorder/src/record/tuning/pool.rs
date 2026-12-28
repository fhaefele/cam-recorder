//! Allocate only after the retired camera process and all borrowers have
//! released the old mapping. Keep servicing the session throughout this work.

use super::PoolUse;
use cam_recorder_budget::{Available, Budget, System, ThisMachine, file_size_limit, slot_layout};
use cam_recorder_camera_protocol::{MOST_IMAGE_BYTES, Opened, driver_buffers};
use cam_recorder_config::{AppliedSession, RequestedSession};
use cam_recorder_events::error_text;
use cam_recorder_images::{FreeError, ImagePool, PoolId, SlotLayout};
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

const LIMIT: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub(super) enum Failure {
    /// No pool remains. Restore may start with None after safe retirement.
    Refused(String),
    /// The caller must end the session.
    Fatal(String),
}

type Answer = Result<ImagePool, Failure>;

enum State {
    Initial,
    Replace(PoolId),
    Restore,
    Waiting(Instant, Receiver<Answer>),
    Failed,
}

struct Job {
    requested: RequestedSession,
    applied: AppliedSession,
    opened: Opened,
    old: Option<ImagePool>,
    usage: PoolUse,
    deadline: Instant,
    reply: SyncSender<Answer>,
}

/// One worker per session. A stalled system call cannot trigger another
/// allocation, even if the caller tries to restore the previous settings.
pub(super) struct Allocator {
    orders: SyncSender<Job>,
    cancelled: Arc<AtomicBool>,
    state: State,
}

impl Drop for Allocator {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

impl Allocator {
    pub fn new() -> io::Result<Self> {
        let (orders, work) = mpsc::sync_channel::<Job>(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        let stop = cancelled.clone();
        thread::Builder::new()
            .name("tuning-pool".into())
            .spawn(move || {
                for mut job in work {
                    let result = job.replace(&stop, &ThisMachine, file_size_limit());
                    if job.reply.send(result).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            orders,
            cancelled,
            state: State::Initial,
        })
    }

    /// Requires a settled process with its socket closed. Return the last
    /// allocated pool here, including after a failed handover or Start.
    pub fn start(
        &mut self,
        requested: &RequestedSession,
        applied: &AppliedSession,
        opened: &Opened,
        old: Option<ImagePool>,
        usage: PoolUse,
    ) -> Result<(), String> {
        let matches = match (&self.state, &old) {
            (State::Initial, Some(_)) | (State::Restore, None) => true,
            (State::Replace(id), Some(pool)) => *id == pool.id(),
            _ => false,
        };
        if !matches {
            return Err("cannot replace an unexpected or outstanding image pool".into());
        }
        let deadline = Instant::now() + LIMIT;
        // A late pool stays on the worker for disposal if the session stops.
        let (reply, answer) = mpsc::sync_channel(0);
        let job = Job {
            requested: requested.clone(),
            applied: applied.clone(),
            opened: opened.clone(),
            old,
            usage,
            deadline,
            reply,
        };
        self.orders
            .try_send(job)
            .map_err(|_| "the image pool worker is unavailable")?;
        self.state = State::Waiting(deadline, answer);
        Ok(())
    }

    pub fn poll(&mut self) -> Option<Answer> {
        let State::Waiting(deadline, answer) = &self.state else {
            return None;
        };
        let result = if Instant::now() >= *deadline {
            self.cancelled.store(true, Ordering::Release);
            Err(timeout())
        } else {
            match answer.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => {
                    Err(Failure::Fatal("the image pool worker stopped".into()))
                }
            }
        };
        self.state = match &result {
            Ok(pool) => State::Replace(pool.id()),
            Err(Failure::Refused(_)) => State::Restore,
            Err(Failure::Fatal(_)) => State::Failed,
        };
        Some(result)
    }
}

fn timeout() -> Failure {
    Failure::Fatal("timed out replacing image storage".into())
}

impl Job {
    fn replace(
        &mut self,
        stop: &AtomicBool,
        system: &impl System,
        file_limit: Option<u64>,
    ) -> Answer {
        let check_time = || {
            if stop.load(Ordering::Acquire) || Instant::now() >= self.deadline {
                return Err(timeout());
            }
            Ok(())
        };
        if let Some(mut pool) = self.old.take() {
            if pool.usage().granted != 0 {
                return Err(Failure::Fatal(
                    "the retired camera still holds image grants".into(),
                ));
            }
            loop {
                check_time()?;
                match pool.free() {
                    Ok(()) => break,
                    Err(FreeError::ImagesInUse(old)) => {
                        pool = old;
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => return Err(Failure::Fatal(error_text(&error))),
                }
            }
        }
        check_time()?;
        let (budget, layout) = self.budget()?;
        let directory = self.requested.directory();
        // A slow filesystem must not leave the memory measurement stale.
        let disk_bytes = Available::measure_disk(system, directory)
            .map_err(|error| Failure::Refused(error_text(&error)))?;
        check_time()?;
        let memory_bytes = Available::measure_memory(system)
            .map_err(|error| Failure::Refused(error_text(&error)))?;
        // Live is already running. Reserve its full budget, without dropping
        // preview or taking credit for any previously resident pages.
        self.usage
            .require(
                &budget,
                Available {
                    memory_bytes,
                    disk_bytes,
                },
                directory,
                file_limit,
                0,
            )
            .map_err(Failure::Refused)?;
        let slots = budget
            .pool_slots()
            .map_err(|error| Failure::Refused(error.to_string()))?;
        check_time()?;
        ImagePool::allocate(layout, slots, memory_bytes)
            .map_err(|error| Failure::Refused(error_text(&error)))
    }

    fn budget(&self) -> Result<(Budget, SlotLayout), Failure> {
        let settings = self.applied.settings();
        if self.requested.applied(&self.opened.applied).as_ref() != Ok(&self.applied)
            || self.opened.cameras.len() != settings.cameras.len()
        {
            return Err(Failure::Fatal(
                "the open cameras differ from the verified settings".into(),
            ));
        }
        let layout = slot_layout(settings).map_err(|error| Failure::Refused(error.to_string()))?;
        let mut counts = std::collections::BTreeMap::new();
        for (name, shape) in layout.shapes() {
            let expected = driver_buffers(shape, self.requested.settings().hardware.frame_rate_hz);
            let Some(camera) = self.opened.cameras.get(&name).filter(|camera| {
                camera.serial == settings.cameras[&name].hardware_id
                    && camera.driver_buffers == expected
            }) else {
                return Err(Failure::Fatal(format!(
                    "unexpected camera or buffer count for {name}"
                )));
            };
            if shape.bytes() > MOST_IMAGE_BYTES {
                return Err(Failure::Refused(format!(
                    "an image of {name} is too large for the camera process"
                )));
            }
            counts.insert(camera.serial.clone(), u64::from(camera.driver_buffers));
        }
        let budget = self
            .usage
            .estimate(settings, &counts)
            .map_err(Failure::Refused)?;
        Ok((budget, layout))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cam_recorder_camera_protocol::{BoardFacts, CameraFacts};
    use cam_recorder_config::{CameraReadback, DeclaredSession, Readback};
    use cam_recorder_images::CameraPool;
    use cam_recorder_model::CameraName::{Camera1, Camera2};
    use std::{os::unix::net::UnixStream, path::Path};

    struct Machine {
        disk: u64,
        memory: u64,
    }

    impl System for Machine {
        fn available_memory_bytes(&self) -> io::Result<u64> {
            Ok(self.memory)
        }

        fn free_disk_bytes(&self, directory: &Path) -> io::Result<u64> {
            assert_eq!(directory, Path::new("/recordings"));
            Ok(self.disk)
        }
    }

    fn fixture() -> Job {
        let data = br#"schema_version = 2
[hardware]
board_serial = "synthetic"
frame_rate_hz = 200
pulse_width_us = 12
[camera]
roi = [0, 0, 80, 60]
pixel_format = "Mono8"
exposure_time_us = 1000
[camera1]
hardware_id = "left"
[camera2]
hardware_id = "right"
[recording]
directory = "recordings"
pre_trigger_frames = 1
post_trigger_frames = 2
[preview]
enabled = true
"#;
        let requested = DeclaredSession::parse(data)
            .unwrap()
            .with_directory(Path::new("/recordings"))
            .unwrap();
        let settings = requested.settings();
        let layout = slot_layout(settings).unwrap();
        let camera = CameraFacts {
            serial: "left".into(),
            model: "synthetic".into(),
            connector: 1,
            channel: 0,
            driver_buffers: 30,
            sensor_readout_us: 300.0,
            highest_acquisition_rate_hz: 250.0,
            highest_transfer_rate_hz: 225.0,
            link: Ok("simulated".into()),
        };
        let values = CameraReadback {
            pixel_format: settings.pixel_format,
            settings: settings.cameras[&Camera1].settings.clone(),
        };
        let opened = Opened {
            board: BoardFacts {
                serial: "synthetic".into(),
                model: "synthetic".into(),
                applet: "synthetic".into(),
                sdk_version: "0".into(),
            },
            board_hz: None,
            generator: Camera1,
            cameras: [
                (
                    Camera2,
                    CameraFacts {
                        serial: "right".into(),
                        connector: 2,
                        channel: 1,
                        ..camera.clone()
                    },
                ),
                (Camera1, camera),
            ]
            .into(),
            applied: Readback {
                frame_rate_hz: 200.0,
                pulse_width_us: 12.0,
                cameras: [("left".into(), values.clone()), ("right".into(), values)].into(),
            },
            warnings: vec![],
        };
        Job {
            applied: requested.applied(&opened.applied).unwrap(),
            requested,
            opened,
            old: Some(ImagePool::allocate(layout, 1u32.try_into().unwrap(), 1 << 20).unwrap()),
            usage: PoolUse::Recording {
                player_running: false,
            },
            deadline: Instant::now() + LIMIT,
            reply: mpsc::sync_channel(0).0,
        }
    }

    #[test]
    fn replacement_needs_the_entire_budget_with_preview_and_actual_driver_buffers() {
        let mut job = fixture();
        let old = job.old.as_ref().unwrap().id();
        let (budget, _) = job.budget().unwrap();
        assert_eq!(budget.acquisition_buffer_bytes, 2 * 30 * 80 * 60);
        assert!(budget.preview_worker_bytes > 0);
        let mut machine = Machine {
            disk: budget.disk_total_bytes as u64,
            memory: budget.peak_memory_bytes as u64 - 1,
        };
        let file = budget.recording_file_bytes as u64;
        let stop = AtomicBool::new(false);
        let refused = |job: &mut Job, machine: &Machine, file| {
            let Err(Failure::Refused(reason)) = job.replace(&stop, machine, Some(file)) else {
                panic!("expected an ordinary resource refusal");
            };
            reason
        };
        assert!(refused(&mut job, &machine, file).contains("memory"));
        assert!(job.old.is_none());
        machine.memory += 1;
        machine.disk -= 1;
        assert!(refused(&mut job, &machine, file).contains("disk"));
        machine.disk += 1;
        assert!(refused(&mut job, &machine, file - 1).contains("size of a file"));
        let pool = job.replace(&stop, &machine, Some(file)).unwrap();
        assert_ne!(pool.id(), old);
        assert_eq!(u128::from(pool.bytes()), budget.shared_memory_bytes);
        job.opened.cameras.get_mut(&Camera1).unwrap().driver_buffers = 0;
        assert!(matches!(job.budget(), Err(Failure::Fatal(_))));
    }

    #[test]
    fn replacement_and_restore_keep_the_running_player_in_the_budget() {
        let mut job = fixture();
        let (mut startup, _) = job.budget().unwrap();
        assert_eq!(startup.player_bytes, 0);
        assert_eq!(startup.fit_web(u64::MAX, || Ok(u64::MAX)), (None, None));
        assert!(startup.player_bytes > 0);
        let mut machine = Machine {
            memory: startup.peak_memory_bytes as u64 - 1,
            disk: startup.disk_total_bytes as u64,
        };
        job.usage = PoolUse::Recording {
            player_running: true,
        };
        let stop = AtomicBool::new(false);
        for replacing in [true, false] {
            assert_eq!(job.old.is_some(), replacing);
            assert!(matches!(
                job.replace(&stop, &machine, None),
                Err(Failure::Refused(reason)) if reason.contains("memory")
            ));
        }
        machine.memory += 1;
        let pool = job.replace(&stop, &machine, None).unwrap();
        assert_eq!(u128::from(pool.bytes()), startup.shared_memory_bytes);
    }

    #[test]
    fn rounded_rates_do_not_change_the_buffers_reserved_for_preview_or_return() {
        use cam_recorder_session::RestartPurpose;
        let mut job = fixture();
        // Allocation at 200 Hz precedes readback. The rounded rate would
        // cross the threshold from 30 buffers to 31 per camera.
        job.opened.applied.frame_rate_hz = 200.01;
        job.applied = job.requested.applied(&job.opened.applied).unwrap();
        for purpose in [RestartPurpose::Preview(Camera1), RestartPurpose::Restore] {
            job.usage = PoolUse::for_change(purpose, &job.requested, true).unwrap();
            let (budget, layout) = job.budget().unwrap();
            for (_, shape) in layout.shapes() {
                assert_eq!(
                    driver_buffers(shape, job.applied.settings().hardware.frame_rate_hz),
                    31
                );
            }
            assert_eq!(budget.acquisition_buffer_bytes, 2 * 30 * 80 * 60);
        }
    }

    #[test]
    fn only_a_disarmed_sensor_preview_can_drop_the_segment_slots() {
        use cam_recorder_session::RestartPurpose;
        let mut job = fixture();
        let stop = AtomicBool::new(false);
        let usage = |purpose| PoolUse::for_change(purpose, &job.requested, true).unwrap();
        job.usage = usage(RestartPurpose::Restore);
        let (recording, layout) = job.budget().unwrap();
        job.usage = usage(RestartPurpose::Preview(Camera1));
        let (view, _) = job.budget().unwrap();
        assert_eq!(view.acquisition_buffer_bytes, 2 * 30 * 80 * 60);
        assert!(view.preview_worker_bytes > 0 && view.player_bytes > 0);
        assert!(view.peak_memory_bytes < recording.peak_memory_bytes);
        let mut machine = Machine {
            memory: recording.peak_memory_bytes as u64,
            disk: recording.disk_total_bytes as u64,
        };
        let limit = recording.recording_file_bytes as u64;
        // The small pool fits all three limits. The return still has to fit.
        for (memory, disk, file) in [(1, 0, 0), (0, 1, 0), (0, 0, 1)] {
            let short = Machine {
                memory: machine.memory - memory,
                disk: machine.disk - disk,
            };
            assert!(matches!(
                job.replace(&stop, &short, Some(limit - file)),
                Err(Failure::Refused(_))
            ));
        }
        let pool = job.replace(&stop, &machine, Some(limit)).unwrap();
        assert_eq!(pool.slots(), 1 + 4);
        assert_eq!(pool.bytes(), 5 * layout.slot_bytes() as u64);
        job.old = Some(pool);
        job.usage = PoolUse::for_change(RestartPurpose::Restore, &job.requested, true).unwrap();
        machine.memory -= 1;
        assert!(matches!(
            job.replace(&stop, &machine, None),
            Err(Failure::Refused(_))
        ));
        machine.memory += 1;
        let restored = job.replace(&stop, &machine, Some(limit)).unwrap();
        assert_eq!(u128::from(restored.bytes()), recording.shared_memory_bytes);
        assert!(restored.slots() > 5);
    }

    #[test]
    fn outstanding_grants_and_leases_prevent_any_replacement() {
        let machine = Machine { disk: 0, memory: 0 };
        let stop = AtomicBool::new(false);
        let mut job = fixture();
        let _grant = job.old.as_ref().unwrap().grant().unwrap();
        assert!(
            matches!(job.replace(&stop, &machine, None), Err(Failure::Fatal(reason)) if reason.contains("grants"))
        );

        let mut job = fixture();
        let pool = job.old.as_ref().unwrap();
        let lease = {
            let (send, receive) = UnixStream::pair().unwrap();
            pool.send_to(&send).unwrap();
            let camera = CameraPool::receive_from(&receive).unwrap();
            camera.add_grant(pool.grant().unwrap()).unwrap();
            pool.accept(camera.begin().unwrap().finish()).unwrap()
        };
        job.deadline = Instant::now() + Duration::from_millis(10);
        assert!(
            matches!(job.replace(&stop, &machine, None), Err(Failure::Fatal(reason)) if reason.contains("timed out"))
        );
        drop(lease);
    }

    #[test]
    fn timeout_is_terminal_even_if_the_worker_later_returns() {
        let (orders, work) = mpsc::sync_channel(1);
        let mut allocator = Allocator {
            orders,
            cancelled: Arc::new(AtomicBool::new(false)),
            state: State::Initial,
        };
        let mut job = fixture();
        let begin = |allocator: &mut Allocator, old| {
            allocator.start(
                &job.requested,
                &job.applied,
                &job.opened,
                old,
                PoolUse::Recording {
                    player_running: false,
                },
            )
        };
        assert!(begin(&mut allocator, None).is_err());
        begin(&mut allocator, job.old.take()).unwrap();
        let pending = work.try_recv().unwrap();
        assert!(begin(&mut allocator, None).is_err());
        assert!(allocator.poll().is_none());
        let State::Waiting(deadline, _) = &mut allocator.state else {
            unreachable!()
        };
        *deadline = Instant::now();
        assert!(matches!(allocator.poll(), Some(Err(Failure::Fatal(_)))));
        assert!(pending.reply.send(Ok(pending.old.unwrap())).is_err());
        assert!(begin(&mut allocator, None).is_err());
        assert!(allocator.poll().is_none());
    }
}
