//! Check Apply while the old acquisition still delivers images. Nothing on
//! the worker owns a camera, an image lease or a reference to the mapping.

use cam_recorder_budget::{Available, Budget, System, ThisMachine, file_size_limit, slot_layout};
use cam_recorder_camera_protocol::{MOST_IMAGE_BYTES, driver_buffers};
use cam_recorder_config::{AppliedSession, CameraReadback, Readback, RequestedSession};
use cam_recorder_events::error_text;
use cam_recorder_images::{ImagePool, PageResidence};
use cam_recorder_session::Revision;
use cam_recorder_tuning::{FieldError, Limits, check_draft, check_exposure};
use std::{
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::mpsc::{self, Receiver, SyncSender, TryRecvError},
    thread,
    time::{Duration, Instant},
};

const LIMIT: Duration = Duration::from_secs(2);

/// Take this just before each handover. Only locked pages are certain
/// to remain resident until the worker measures free memory.
#[derive(Clone, Copy)]
pub(super) struct ActivePool {
    locked_bytes: u64,
}

impl From<&ImagePool> for ActivePool {
    fn from(pool: &ImagePool) -> Self {
        Self {
            locked_bytes: match pool.page_residence() {
                PageResidence::Locked => pool.bytes(),
                PageResidence::Present => 0,
            },
        }
    }
}

type Answer = Result<Budget, String>;
type Work = Box<dyn FnOnce() -> Answer + Send>;

enum State {
    Idle,
    Waiting(Instant),
    Discard,
}

/// One worker for the whole run, even if a filesystem never answers.
/// The owner pairs the sole outstanding check with its camera action.
pub(super) struct Preflight {
    orders: SyncSender<Work>,
    answers: Receiver<Answer>,
    state: State,
}

impl Preflight {
    fn channels() -> (Self, Receiver<Work>, SyncSender<Answer>) {
        let (orders, work) = mpsc::sync_channel(1);
        let (done, answers) = mpsc::sync_channel(1);
        let owner = Self {
            orders,
            answers,
            state: State::Idle,
        };
        (owner, work, done)
    }

    pub fn new() -> io::Result<Self> {
        let (owner, work, done) = Self::channels();
        thread::Builder::new()
            .name("apply-check".into())
            .spawn(move || {
                for check in work {
                    let result = catch_unwind(AssertUnwindSafe(check))
                        .unwrap_or_else(|panic| Err(super::panicked(&*panic).reason));
                    if done.send(result).is_err() {
                        break;
                    }
                }
            })?;
        Ok(owner)
    }

    /// Report a failure here or from poll as NotStarted. Retire the old
    /// acquisition only for a success that still belongs to the current action.
    pub fn start(
        &mut self,
        current: &AppliedSession,
        candidate: &RequestedSession,
        limits: &Limits,
        pool: ActivePool,
        player_running: bool,
    ) -> Result<(), String> {
        let deadline = Instant::now() + LIMIT;
        if matches!(self.state, State::Discard) {
            let _ = self.poll();
        }
        if self.pending() {
            return Err("a previous settings check is still pending".into());
        }
        let current = current.clone();
        let candidate = candidate.clone();
        let limits = limits.clone();
        let work = move || {
            check(
                &current,
                &candidate,
                &limits,
                pool,
                player_running,
                &ThisMachine,
                file_size_limit(),
            )
        };
        self.orders
            .try_send(Box::new(work))
            .map_err(|_| "the settings check worker is unavailable")?;
        self.state = State::Waiting(deadline);
        Ok(())
    }

    /// Also true for a cancelled or timed-out check until its answer is drained.
    pub fn pending(&self) -> bool {
        !matches!(self.state, State::Idle)
    }

    /// Stop or camera loss invalidates even a success already waiting in the queue.
    pub fn cancel(&mut self) {
        if self.pending() {
            self.state = State::Discard;
        }
    }

    pub fn poll(&mut self) -> Option<Answer> {
        if !self.pending() {
            return None;
        }
        let answer = match self.answers.try_recv() {
            Ok(answer) => Some(answer),
            Err(TryRecvError::Disconnected) => {
                Some(Err("the settings check worker stopped".into()))
            }
            Err(TryRecvError::Empty) => None,
        };
        let expired = matches!(self.state, State::Waiting(deadline) if Instant::now() >= deadline);
        let discard = matches!(self.state, State::Discard);
        if answer.is_some() {
            self.state = State::Idle;
        } else if expired {
            self.state = State::Discard;
        }
        if expired {
            Some(Err("timed out checking the proposed settings".into()))
        } else if discard {
            None
        } else {
            answer
        }
    }
}

fn problems(errors: Vec<FieldError>) -> String {
    errors
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

/// The proposal must fit the recording format even if the cameras take
/// every value exactly. These temporary values never count as measurements.
/// Startup checks the actual readback and snapshot revision again.
fn proposed_values(candidate: &RequestedSession) -> Result<AppliedSession, String> {
    let settings = candidate.settings();
    let cameras = settings.cameras.values().map(|camera| {
        let values = CameraReadback {
            pixel_format: settings.pixel_format,
            settings: camera.settings.clone(),
        };
        (camera.hardware_id.clone(), values)
    });
    candidate
        .applied(&Readback {
            frame_rate_hz: settings.hardware.frame_rate_hz,
            pulse_width_us: settings.hardware.pulse_width_us,
            cameras: cameras.collect(),
        })
        .map_err(|error| error.to_string())
}

fn check(
    current: &AppliedSession,
    candidate: &RequestedSession,
    limits: &Limits,
    pool: ActivePool,
    player_running: bool,
    system: &impl System,
    file_limit: Option<u64>,
) -> Answer {
    let settings = candidate.settings();
    if !limits.cameras.keys().eq(settings.cameras.keys()) {
        return Err("the camera limits do not cover the proposed group".into());
    }
    let allowed = check_draft(current, &candidate.tuned_values(), limits).map_err(problems)?;
    if allowed != *candidate {
        return Err("the proposed session changes settings outside Camera Tuning".into());
    }
    check_exposure(settings, limits).map_err(|conflict| problems(conflict.errors))?;
    Revision::new(0, allowed, proposed_values(candidate)?).map_err(|error| error.to_string())?;

    let layout = slot_layout(settings).map_err(|error| error.to_string())?;
    let mut counts = std::collections::BTreeMap::new();
    for (name, shape) in layout.shapes() {
        if shape.bytes() > MOST_IMAGE_BYTES {
            return Err(format!(
                "an image of {name} is too large for the camera process"
            ));
        }
        let count = driver_buffers(shape, settings.hardware.frame_rate_hz);
        counts.insert(
            settings.cameras[&name].hardware_id.clone(),
            u64::from(count),
        );
    }
    let budget = Budget::for_session(settings, &counts, player_running)
        .map_err(|error| error.to_string())?;
    if let Some(shortage) = file_limit.and_then(|limit| budget.file_size_shortage(limit)) {
        return Err(shortage.to_string());
    }
    let directory = candidate.directory();
    let mut available =
        Available::measure(system, directory).map_err(|error| error_text(&error))?;
    // The pool is reused or released before allocation. If a smaller
    // session keeps a larger pool, its surplus slots are still occupied.
    let covered = budget
        .shared_memory_bytes
        .min(u128::from(pool.locked_bytes));
    available.memory_bytes = available.memory_bytes.saturating_add(covered as u64);
    budget
        .require(&available, directory)
        .map_err(|error| error.to_string())?;
    Ok(budget)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cam_recorder_config::DeclaredSession;
    use cam_recorder_tuning::{CameraRanges, SettingRange};
    use std::path::Path;

    const NO_CREDIT: ActivePool = ActivePool { locked_bytes: 0 };
    const AMPLE: Machine = Machine {
        memory: u64::MAX,
        disk: u64::MAX,
    };

    struct Machine {
        memory: u64,
        disk: u64,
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

    fn session(directory: &str) -> RequestedSession {
        DeclaredSession::parse(include_bytes!(
            "../../../session-file/tests/data/session.toml"
        ))
        .unwrap()
        .with_directory(Path::new(directory))
        .unwrap()
    }

    fn fixture() -> (AppliedSession, RequestedSession, Limits) {
        let current = proposed_values(&session("/recordings")).unwrap();
        let range = |highest| SettingRange {
            lowest: 0.0,
            highest,
            step: None,
        };
        let camera = CameraRanges {
            pixel_formats: vec![current.settings().pixel_format],
            offset_x: range(8192.0),
            offset_y: range(8192.0),
            width: range(8192.0),
            height: range(8192.0),
            exposure_time_us: range(10000.0),
            gain_db: range(24.0),
            black_level: range(255.0),
            gamma: range(4.0),
        };
        let mut values = current.tuned_values();
        let limits = Limits {
            cameras: values
                .cameras
                .keys()
                .map(|&name| (name, camera.clone()))
                .collect(),
            rate_margin: 0.005,
            frame_rate_hz: range(250.0),
        };
        values.frame_rate_hz = 200.0;
        for value in values.cameras.values_mut() {
            value.readout_region = [0.0, 0.0, 320.0, 240.0];
        }
        let candidate = current.with_tuned_values(&values).unwrap();
        (current, candidate, limits)
    }

    #[test]
    fn only_a_tunable_and_storable_candidate_can_pass() {
        let (current, candidate, limits) = fixture();
        let refused = |request| {
            check(&current, &request, &limits, NO_CREDIT, false, &AMPLE, None).unwrap_err()
        };
        assert!(refused(session("/another")).contains("outside Camera Tuning"));
        let mut values = candidate.tuned_values();
        values.frame_rate_hz = 251.0;
        assert!(refused(current.with_tuned_values(&values).unwrap()).contains("frame_rate_hz"));
        values.frame_rate_hz = 200.0;
        let first = *values.cameras.keys().next().unwrap();
        values.cameras.get_mut(&first).unwrap().exposure_time_us = 5000.0;
        assert!(refused(current.with_tuned_values(&values).unwrap()).contains("exposure_time_us"));
        let mut values = candidate.tuned_values();
        values.cameras.get_mut(&first).unwrap().readout_region = [0.0, 0.0, 8192.0, 8192.0];
        assert!(
            refused(current.with_tuned_values(&values).unwrap())
                .contains("recording can only hold")
        );
    }

    #[test]
    fn candidate_costs_use_its_own_images_rate_and_recording_limits() {
        let (current, candidate, limits) = fixture();
        let estimate = |machine: &Machine, file_limit, pool| {
            check(
                &current, &candidate, &limits, pool, false, machine, file_limit,
            )
        };
        let budget = estimate(&AMPLE, None, NO_CREDIT).unwrap();
        // Three cameras, 150 ms of buffers at 200 Hz.
        let bytes = candidate.settings().pixel_format.bytes_per_sample() as u128;
        assert_eq!(budget.acquisition_buffer_bytes, 3 * 30 * 320 * 240 * bytes);
        let shared = budget.shared_memory_bytes as u64;
        let file = budget.recording_file_bytes as u64;
        let mut machine = Machine {
            memory: budget.peak_memory_bytes as u64 - shared,
            disk: budget.disk_total_bytes as u64,
        };
        let pool = ActivePool {
            locked_bytes: shared,
        };
        assert!(shared > file);
        assert_eq!(estimate(&machine, Some(shared), pool).unwrap(), budget);
        assert!(
            estimate(&machine, Some(shared - 1), pool)
                .unwrap_err()
                .contains("shared image pool exceeds the limit")
        );
        assert!(
            estimate(&machine, None, NO_CREDIT)
                .unwrap_err()
                .contains("memory")
        );
        machine.disk -= 1;
        assert!(estimate(&machine, None, pool).unwrap_err().contains("disk"));
        machine.disk += 1;
        machine.memory -= 1;
        let larger = ActivePool {
            locked_bytes: shared + 1,
        };
        assert!(
            estimate(&machine, None, larger)
                .unwrap_err()
                .contains("memory")
        );
    }

    #[test]
    fn apply_reserves_only_the_player_that_was_admitted() {
        let (current, candidate, limits) = fixture();
        let estimate = |machine: &Machine, running| {
            check(
                &current, &candidate, &limits, NO_CREDIT, running, machine, None,
            )
        };
        let mut startup = estimate(&AMPLE, false).unwrap();
        assert_eq!(startup.player_bytes, 0);
        assert_eq!(startup.fit_web(u64::MAX, || Ok(u64::MAX)), (None, None));
        assert!(startup.player_bytes > 0);
        let mut machine = Machine {
            memory: startup.peak_memory_bytes as u64 - 1,
            disk: startup.disk_total_bytes as u64,
        };
        assert!(estimate(&machine, true).unwrap_err().contains("memory"));
        assert!(estimate(&machine, false).is_ok());
        machine.memory += 1;
        assert_eq!(estimate(&machine, true).unwrap(), startup);
    }

    #[test]
    fn the_worker_refuses_a_directory_change_before_consulting_the_disk() {
        let (current, _, limits) = fixture();
        let mut owner = Preflight::new().unwrap();
        owner
            .start(&current, &session("/another"), &limits, NO_CREDIT, false)
            .unwrap();
        let error = owner.answers.recv_timeout(LIMIT).unwrap().unwrap_err();
        assert!(error.contains("outside Camera Tuning"), "{error}");
    }

    #[test]
    fn a_stalled_or_cancelled_job_cannot_answer_a_retry() {
        let (current, candidate, limits) = fixture();
        let (mut owner, work, done) = Preflight::channels();
        let begin =
            |owner: &mut Preflight| owner.start(&current, &candidate, &limits, NO_CREDIT, false);
        let success = || {
            check(
                &current, &candidate, &limits, NO_CREDIT, false, &AMPLE, None,
            )
        };
        begin(&mut owner).unwrap();
        drop(work.try_recv().unwrap());
        assert!(owner.poll().is_none());
        owner.state = State::Waiting(Instant::now());
        assert!(owner.poll().unwrap().unwrap_err().contains("timed out"));
        assert!(owner.poll().is_none());
        assert!(begin(&mut owner).is_err());
        assert!(work.try_recv().is_err());
        done.try_send(success()).unwrap();

        // The retry drains the old answer even if nobody polled between attempts.
        begin(&mut owner).unwrap();
        drop(work.try_recv().unwrap());
        assert!(owner.poll().is_none());
        done.try_send(success()).unwrap();
        owner.cancel();
        assert!(owner.poll().is_none());
        assert!(!owner.pending());

        begin(&mut owner).unwrap();
        drop(work.try_recv().unwrap());
        done.try_send(success()).unwrap();
        owner.state = State::Waiting(Instant::now());
        assert!(owner.poll().unwrap().unwrap_err().contains("timed out"));
        assert!(!owner.pending());

        begin(&mut owner).unwrap();
        drop(work.try_recv().unwrap());
        done.try_send(success()).unwrap();
        assert!(owner.poll().unwrap().is_ok());
        assert!(!owner.pending());
    }
}
