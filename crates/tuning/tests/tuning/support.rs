//! Three cameras that behave like the measured ones, without any hardware.

use std::collections::BTreeMap;

use cam_recorder_config::{
    AppliedSession, CameraReadback, CameraSettings, DeclaredSession, RequestedSession, TunedCamera,
    TunedValues,
};
use cam_recorder_events::HostNanos;
use cam_recorder_model::{CameraName, PixelFormat, RunId};
use cam_recorder_tuning::{
    Accepted, Action, CameraAction, CameraRanges, CameraReport, CameraSpeed, CameraTask, Command,
    Committed, FileContent, FileProblem, LastingAction, LastingTask, Lease, Limits, RecoveryId,
    Refusal, RefusalReason, Request, SettingRange, Trial, TriggerReadback, Tuning, judge,
};

pub const SESSION: &str = r#"
schema_version = 2
[hardware]
board_serial = "board-7"
frame_rate_hz = 100
pulse_width_us = 12
[camera]
roi = [16, 32, 800, 600]
exposure_time_us = 3000
[camera1]
hardware_id = "cam-left"
gain_db = 6
[camera2]
hardware_id = "cam-right"
[camera4]
hardware_id = "cam-back"
[recording]
directory = "/srv/recordings"
pre_trigger_frames = 40
post_trigger_frames = 85
"#;

pub fn session() -> RequestedSession {
    session_with_pulse(12.0)
}

/// The width of the trigger pulse cannot be tuned, so it comes from the file.
pub fn session_with_pulse(width_us: f64) -> RequestedSession {
    let text = SESSION.replace(
        "pulse_width_us = 12",
        &format!("pulse_width_us = {width_us:?}"),
    );
    let declared = DeclaredSession::parse(text.as_bytes()).unwrap();
    declared.with_directory("/srv/recordings".as_ref()).unwrap()
}

pub fn range(lowest: f64, highest: f64, step: Option<f64>) -> SettingRange {
    SettingRange {
        lowest,
        highest,
        step,
    }
}

pub fn ranges() -> CameraRanges {
    CameraRanges {
        pixel_formats: vec![PixelFormat::Mono8, PixelFormat::Mono12],
        offset_x: range(0.0, 2447.0, Some(16.0)),
        offset_y: range(0.0, 2047.0, Some(4.0)),
        width: range(32.0, 2448.0, Some(16.0)),
        height: range(8.0, 2048.0, Some(4.0)),
        exposure_time_us: range(6.0, 33_000.0, Some(0.5)),
        gain_db: range(0.0, 24.0, None),
        black_level: range(-8.0, 63.75, None),
        gamma: range(0.25, 4.0, None),
    }
}

pub fn limits() -> Limits {
    let names = [
        CameraName::Camera1,
        CameraName::Camera2,
        CameraName::Camera4,
    ];
    Limits {
        frame_rate_hz: range(1.0, 10_000.0, None),
        rate_margin: 0.005,
        cameras: names.map(|name| (name, ranges())).into(),
    }
}

/// The rate that a camera reports with these settings.
pub fn speed(settings: &CameraSettings) -> CameraSpeed {
    let readout_us = (settings.readout_region.height() as f64 + 268.0) * 2.0205;
    let highest_hz = 1e6 / readout_us.max(settings.exposure_time_us + 263.0);
    CameraSpeed {
        sensor_hz: highest_hz,
        link_hz: highest_hz,
        readout_us,
    }
}

/// What the hardware reports after it was set. An exposure is cut to its step.
pub fn trial(requested: &RequestedSession) -> Trial {
    let settings = requested.settings();
    let cameras = settings.cameras.iter().map(|(name, camera)| {
        let mut own = camera.settings.clone();
        own.exposure_time_us = (own.exposure_time_us * 2.0).floor() / 2.0;
        let report = CameraReport {
            hardware_id: camera.hardware_id.clone(),
            speed: speed(&own),
            readback: CameraReadback {
                pixel_format: settings.pixel_format,
                settings: own,
            },
        };
        (*name, Ok(report))
    });
    Trial {
        trigger: Ok(TriggerReadback {
            frame_rate_hz: settings.hardware.frame_rate_hz,
            pulse_width_us: settings.hardware.pulse_width_us,
        }),
        cameras: cameras.collect(),
        board_hz: Some(5000.0),
    }
}

pub fn report(trial: &mut Trial, camera: CameraName) -> &mut CameraReport {
    let report = trial.cameras.get_mut(&camera).unwrap();
    report.as_mut().unwrap()
}

pub fn applied(requested: &RequestedSession) -> AppliedSession {
    judge(requested, &trial(requested), &limits()).unwrap()
}

pub fn camera(values: &mut TunedValues, name: CameraName) -> &mut TunedCamera {
    values.cameras.get_mut(&name).unwrap()
}

pub fn changed(change: impl FnOnce(&mut TunedValues)) -> TunedValues {
    let mut values = applied(&session()).tuned_values();
    change(&mut values);
    values
}

/// A recorder with an operator at the browser tab `tab`.
pub struct Rig {
    pub tuning: Tuning,
    pub lease: Lease,
    commands: u64,
}

pub const TAB: &str = "tab-a";
pub const RUN: RunId = RunId::from_bytes(0x5eed_u128.to_be_bytes());
// Even if the low 64 bits agree, the runs are different.
pub const OLD_RUN: RunId = RunId::from_bytes(((1_u128 << 64) | 0x5eed).to_be_bytes());

impl Rig {
    /// Just started, with the action that makes recording possible.
    pub fn starting() -> (Self, CameraAction) {
        Self::starting_as(RUN)
    }

    pub fn starting_as(run: RunId) -> (Self, CameraAction) {
        Self::starting_with(run, limits())
    }

    pub fn starting_with(run: RunId, limits: Limits) -> (Self, CameraAction) {
        let requested = session();
        let (tuning, action) =
            Tuning::new(run, requested.clone(), &trial(&requested), limits).unwrap();
        let rig = Self {
            tuning,
            lease: Lease { run, number: 0 },
            commands: 0,
        };
        (rig, action)
    }

    /// Ready to record since the time 1000, with `TAB` in control.
    pub fn armed() -> Self {
        let (mut rig, start) = Self::starting();
        assert_eq!(start.task, CameraTask::Restart);
        assert!(rig.tuning.ready(start.id, HostNanos(1000)));
        rig.take_over(TAB);
        rig
    }

    pub fn unlocked() -> Self {
        let mut rig = Self::armed();
        let drain = rig.begin_lasting(Request::Unlock);
        assert_eq!(drain.task, LastingTask::Drain);
        assert!(rig.tuning.drained(drain.id));
        rig
    }

    pub fn next_id(&mut self) -> String {
        self.commands += 1;
        format!("command-{}", self.commands)
    }

    pub fn take_over(&mut self, tab: &str) {
        let id = self.next_id();
        let version = self.tuning.status().version;
        let handled = self.tuning.command(tab, &id, Command::TakeOver { version });
        self.lease = handled.reply.unwrap().lease.unwrap();
    }

    pub fn in_control(&self, request: Request) -> Command {
        Command::InControl {
            lease: self.lease,
            version: self.tuning.status().version,
            request,
        }
    }

    /// Sends a request of `TAB` with the current version.
    pub fn send(&mut self, request: Request) -> (Result<Accepted, Refusal>, Option<Action>) {
        let id = self.next_id();
        let command = self.in_control(request);
        let handled = self.tuning.command(TAB, &id, command);
        (handled.reply, handled.action)
    }

    /// Sends a request that is accepted and needs no action.
    pub fn accept(&mut self, request: Request) {
        let (reply, action) = self.send(request);
        reply.unwrap();
        assert_eq!(action, None);
    }

    /// Sends a request that is accepted and needs the cameras.
    pub fn begin(&mut self, request: Request) -> CameraAction {
        let (reply, action) = self.send(request);
        reply.unwrap();
        match action {
            Some(Action::Cameras(action)) => action,
            other => panic!("{other:?}"),
        }
    }

    /// Sends a request that is accepted and needs work without the cameras.
    pub fn begin_lasting(&mut self, request: Request) -> LastingAction {
        let (reply, action) = self.send(request);
        reply.unwrap();
        match action {
            Some(Action::Lasting(action)) => action,
            other => panic!("{other:?}"),
        }
    }

    pub fn lose(&mut self) -> RecoveryId {
        self.tuning.cameras_lost("a cable").unwrap()
    }

    /// The cameras are open again with the settings of the current revision.
    pub fn recover(&mut self, id: RecoveryId) -> Option<CameraAction> {
        let trial = trial(&self.tuning.current().requested);
        self.tuning.recovered(id, &trial)
    }

    /// Sends a request that must be refused without any effect.
    pub fn refused(&mut self, request: Request) -> RefusalReason {
        let before = self.tuning.status();
        let (reply, action) = self.send(request);
        assert_eq!(action, None);
        assert_eq!(self.tuning.status(), before);
        reply.unwrap_err().reason
    }

    pub fn stage(&mut self, change: impl FnOnce(&mut TunedValues)) {
        let mut values = self.tuning.status().draft;
        change(&mut values);
        self.accept(Request::Stage(values));
    }

    /// Reports what the hardware does with the settings of a [`CameraTask::Configure`].
    pub fn configure(
        &mut self,
        action: CameraAction,
        change: impl FnOnce(&mut Trial),
    ) -> Option<CameraAction> {
        let mut trial = trial(&settings_to_write(&action));
        change(&mut trial);
        self.tuning.configured(action.id, Ok(trial))
    }

    /// Applies the draft without any problem.
    pub fn apply(&mut self) -> u32 {
        let action = self.begin(Request::Apply);
        let commit = self.configure(action, |_| ()).unwrap();
        let number = revision_to_store(&commit);
        let committed = self.tuning.committed(commit.id, Ok(number));
        assert_eq!(committed, Committed::InEffect);
        number
    }

    pub fn can_record(&self) -> bool {
        self.tuning.may_record(HostNanos(u64::MAX)).is_ok()
    }
}

pub fn settings_to_write(action: &CameraAction) -> RequestedSession {
    match &action.task {
        CameraTask::Configure(session) => RequestedSession::clone(session),
        other => panic!("{other:?} instead of new settings"),
    }
}

pub fn revision_to_store(action: &CameraAction) -> u32 {
    match &action.task {
        CameraTask::Commit(revision) => revision.number,
        other => panic!("{other:?} instead of a commit"),
    }
}

/// Every method that ends an action, with a successful result.
pub fn end_every_way(tuning: &mut Tuning, action: &Action) {
    let requested = session();
    end_with(tuning, action, &requested, &trial(&requested));
}

pub fn end_with(tuning: &mut Tuning, action: &Action, requested: &RequestedSession, trial: &Trial) {
    match action {
        Action::Cameras(CameraAction { id, .. }) => {
            assert_eq!(tuning.configured(*id, Ok(trial.clone())), None);
            assert_eq!(tuning.preview_started(*id, Ok(())), None);
            assert_eq!(tuning.committed(*id, Ok(1000)), Committed::Ignored);
            tuning.resumed(*id, Ok(()));
            tuning.waiting_for_input(*id);
            assert!(!tuning.ready(*id, HostNanos(1)));
            assert!(!tuning.restart_failed(*id, "too late".into()));
        }
        Action::Lasting(LastingAction { id, .. }) => {
            assert!(!tuning.drained(*id));
            tuning.file_overdue(*id, "too slow".into());
            tuning.file_done(*id, in_file(requested.clone()));
        }
    }
}

/// A save or a reload that worked.
pub fn in_file(settings: RequestedSession) -> Result<FileContent, FileProblem> {
    Ok(FileContent {
        settings,
        not_synced: None,
    })
}

/// Settings by the name of the camera, for suggestions.
pub fn by_camera<T: Clone, const N: usize>(
    entries: [(CameraName, T); N],
) -> BTreeMap<CameraName, T> {
    entries.into()
}
