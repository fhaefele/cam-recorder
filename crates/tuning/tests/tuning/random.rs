//! Random sequences of commands, delays, faults and vanished tabs.
//!
//! [`World`] holds what is really true: which settings the cameras have and since when
//! the history holds only their images. The rule is that recording is allowed only if
//! those are the settings of the current revision.

use std::collections::BTreeMap;

use cam_recorder_config::{RequestedSession, TunedValues};
use cam_recorder_events::HostNanos;
use cam_recorder_model::CameraName::{self, *};
use cam_recorder_tuning::{
    Action, CameraField, CameraState, Command, Committed, Field, Phase, RefusalReason, Request,
    SuggestionKind, Task, Trial, judge,
};
use proptest::{prelude::*, sample::select};

use crate::support::*;

#[derive(Clone, Debug)]
enum Step {
    /// A tab sends a request, now or with what it knew some time ago.
    Send {
        /// `None` for the tab in control.
        tab: Option<usize>,
        request: Request,
        age: usize,
    },
    TakeOver(usize),
    Claim(usize),
    /// A command arrives a second time.
    Repeat(usize),
    /// The hardware does the open task.
    Work(Outcome),
    /// The open file task ends.
    File(bool),
    /// The result of one of the last tasks arrives again.
    LateResult(usize),
    Lose,
    Recover(Outcome),
    Stop,
}

#[derive(Clone, Copy, Debug)]
enum Outcome {
    Works,
    /// A camera refuses, and others were changed already.
    OneFails(CameraName),
    /// A camera reads back with other settings.
    OneDiffers(CameraName),
    /// Nothing was done.
    NotStarted,
}

fn outcome() -> impl Strategy<Value = Outcome> {
    let camera = || select(&[Camera1, Camera2, Camera4][..]);
    prop_oneof![
        12 => Just(Outcome::Works),
        1 => camera().prop_map(Outcome::OneFails),
        1 => camera().prop_map(Outcome::OneDiffers),
        1 => Just(Outcome::NotStarted),
    ]
}

fn request() -> impl Strategy<Value = Request> {
    // Some of these are too fast for the cameras or not possible at all.
    let values = (
        select(&[50.0, 60.0, 80.0, 100.0, 240.0, 0.0][..]),
        select(&[3000.0, 3500.0, 4200.25, 9990.0][..]),
        select(&[600.0, 604.0, 800.0, 2048.0, 601.0][..]),
    )
        .prop_map(|(rate, exposure, height)| {
            Request::Stage(changed(|values| {
                values.frame_rate_hz = rate;
                camera(values, Camera2).exposure_time_us = exposure;
                camera(values, Camera4).readout_region[1] = 0.0;
                camera(values, Camera4).readout_region[3] = height;
            }))
        });
    let kinds = [
        SuggestionKind::LowerRate,
        SuggestionKind::ShorterExposure,
        SuggestionKind::SmallerRegion,
    ];
    prop_oneof![
        4 => Just(Request::Unlock),
        4 => values,
        6 => Just(Request::Apply),
        4 => Just(Request::Lock),
        2 => Just(Request::Discard),
        1 => Just(Request::Copy(Camera2, CameraField::ExposureTime)),
        1 => Just(Request::Reset(Field::FrameRate)),
        1 => select(kinds.to_vec()).prop_map(Request::UseSuggestion),
        1 => Just(Request::Save),
        1 => Just(Request::Reload),
        1 => Just(Request::Release),
    ]
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        24 => request().prop_map(|request| Step::Send { tab: None, request, age: 0 }),
        4 => (0..2_usize, request(), 0..4_usize)
            .prop_map(|(tab, request, age)| Step::Send { tab: Some(tab), request, age }),
        2 => (0..2_usize).prop_map(Step::TakeOver),
        1 => (0..2_usize).prop_map(Step::Claim),
        1 => (0..20_usize).prop_map(Step::Repeat),
        24 => outcome().prop_map(Step::Work),
        2 => any::<bool>().prop_map(Step::File),
        2 => (0..5_usize).prop_map(Step::LateResult),
        1 => Just(Step::Lose),
        3 => outcome().prop_map(Step::Recover),
    ]
}

/// A tab with every lease and version that it ever saw, the newest last.
#[derive(Default)]
struct Tab {
    seen: Vec<(cam_recorder_tuning::Lease, u64)>,
}

struct World {
    rig: Rig,
    now: u64,
    /// The settings of the cameras, or `None` if they are mixed.
    hardware: Option<TunedValues>,
    /// Since when the history holds only images with these settings.
    history: Option<TunedValues>,
    open: Option<Action>,
    open_file: Option<Action>,
    ended: Vec<Action>,
    tabs: [Tab; 2],
    sent: Vec<(usize, String, Command)>,
    /// Whether recording should be allowed, by the simplest possible reading of the rules.
    admission: bool,
    stopped: bool,
    revisions: BTreeMap<u32, TunedValues>,
}

const TABS: [&str; 2] = ["tab-0", "tab-1"];

impl World {
    fn new() -> Self {
        let (rig, action) = Rig::starting();
        let applied = applied(&session()).tuned_values();
        Self {
            rig,
            now: 100,
            hardware: Some(applied),
            history: None,
            open: Some(action),
            open_file: None,
            ended: Vec::new(),
            tabs: Default::default(),
            sent: Vec::new(),
            admission: false,
            stopped: false,
            revisions: BTreeMap::new(),
        }
    }

    fn step(&mut self, step: Step) {
        self.now += 10;
        match step {
            Step::Send { tab, request, age } => {
                let controller = self.rig.tuning.status().controller;
                let in_control = TABS
                    .iter()
                    .position(|tab| Some(*tab) == controller.as_deref());
                let Some(tab) = tab.or(in_control) else {
                    return;
                };
                let seen = &self.tabs[tab].seen;
                let Some((lease, version)) = seen.len().checked_sub(1 + age).map(|at| seen[at])
                else {
                    return;
                };
                let newest = self.rig.tuning.status().version;
                // Without a delay the tab has just looked at the state.
                let version = if age == 0 { newest } else { version };
                let command = Command::InControl {
                    lease,
                    version,
                    request,
                };
                let accepted = self.send(tab, command);
                assert!(
                    !accepted || version == newest,
                    "an old version was accepted"
                );
            }
            Step::TakeOver(tab) => {
                assert_eq!(self.send(tab, Command::TakeOver), !self.stopped);
            }
            Step::Claim(tab) => {
                let controller = self.rig.tuning.status().controller;
                let free = controller.is_none_or(|other| other == TABS[tab]);
                assert_eq!(self.send(tab, Command::Claim), free && !self.stopped);
            }
            Step::Repeat(which) => {
                if let Some((tab, id, command)) = self.sent.get(which).cloned() {
                    let before = self.rig.tuning.status();
                    let handled = self.rig.tuning.command(TABS[tab], &id, command);
                    assert_eq!(handled.action, None);
                    handled.reply.unwrap();
                    assert_eq!(self.rig.tuning.status(), before);
                }
            }
            Step::Work(outcome) => self.work(outcome),
            Step::File(works) => {
                if let Some(action) = self.open_file.take() {
                    let result = match &action.task {
                        _ if !works => Err("no access".to_owned()),
                        Task::Save(applied) => Ok(session()
                            .with_tuned_values(&applied.tuned_values())
                            .unwrap()),
                        _ => Ok(session()),
                    };
                    self.rig.tuning.file_done(action.id, result);
                    self.ended.push(action);
                }
            }
            Step::LateResult(which) => {
                if let Some(action) = self.ended.iter().rev().nth(which) {
                    let before = self.rig.tuning.status();
                    end_every_way(&mut self.rig.tuning, action.id);
                    assert_eq!(self.rig.tuning.status(), before);
                }
            }
            Step::Lose => {
                self.rig.tuning.cameras_lost("a cable");
                self.hardware = None;
                self.history = None;
                self.admission = false;
                // Draining does not need the cameras.
                if let Some(action) = self.open.take_if(|action| action.task != Task::Drain) {
                    self.ended.push(action);
                }
            }
            Step::Recover(outcome) => {
                if self.rig.tuning.status().cameras == CameraState::Recovering {
                    let requested = self.rig.tuning.current().requested.clone();
                    let trial = self.write(&requested, outcome);
                    if let Some(action) = self.rig.tuning.recovered(trial) {
                        assert_eq!(self.open.replace(action), None);
                    }
                }
            }
            Step::Stop => {
                self.rig.tuning.stop();
                self.stopped = true;
                self.admission = false;
            }
        }
        self.check();
    }

    /// Returns whether the command was accepted.
    fn send(&mut self, tab: usize, command: Command) -> bool {
        let before = self.rig.tuning.status();
        let controls = before.controller.as_deref() == Some(TABS[tab]);
        let id = self.rig.next_id();
        let handled = self.rig.tuning.command(TABS[tab], &id, command.clone());
        let reply = match handled.reply {
            Ok(reply) => reply,
            Err(refusal) => {
                assert_eq!(handled.action, None);
                assert_eq!(self.rig.tuning.status(), before);
                assert_eq!(refusal.version, before.version);
                assert!(controls || refusal.reason != RefusalReason::OutdatedVersion);
                return false;
            }
        };
        if let Some(lease) = reply.lease {
            self.tabs[tab].seen.push((lease, reply.version));
        } else if let Command::InControl { lease, request, .. } = &command {
            assert!(controls);
            let newest = self.tabs[tab].seen.last().unwrap().0;
            assert_eq!(*lease, newest, "an old lease was accepted");
            self.tabs[tab].seen.push((newest, reply.version));
            if *request == Request::Unlock {
                self.admission = false;
                self.history = None;
                // Whatever filled the history is given up.
                self.ended.extend(self.open.take());
            }
        }
        if self.sent.len() < 20 {
            self.sent.push((tab, id, command));
        }
        match handled.action {
            Some(action) if matches!(action.task, Task::Save(_) | Task::Reload) => {
                assert_eq!(self.open_file.replace(action), None);
            }
            Some(action) => assert_eq!(self.open.replace(action), None),
            None => {}
        }
        true
    }

    /// Writes settings to the cameras and reads them back.
    fn write(&mut self, requested: &RequestedSession, outcome: Outcome) -> Result<Trial, String> {
        let mut trial = trial(requested);
        match outcome {
            Outcome::NotStarted => return Err("too little memory".into()),
            Outcome::Works => {
                self.hardware = Some(match judge(requested, &trial, &limits()) {
                    Ok(applied) => applied.tuned_values(),
                    // They have the settings, although they are too slow for them.
                    Err(_) => requested.tuned_values(),
                });
            }
            Outcome::OneFails(name) => {
                self.hardware = None;
                trial.cameras.insert(name, Err("refused".into()));
            }
            Outcome::OneDiffers(name) => {
                self.hardware = None;
                report(&mut trial, name).readback.settings.gain_db += 1.0;
            }
        }
        self.history = None;
        Ok(trial)
    }

    fn work(&mut self, outcome: Outcome) {
        let Some(action) = self.open.take() else {
            return;
        };
        let works = matches!(outcome, Outcome::Works);
        let tuning = &mut self.rig.tuning;
        let next = match &action.task {
            Task::Drain => {
                assert_eq!(tuning.drained(action.id), !self.stopped);
                None
            }
            Task::Configure(requested) => {
                let trial = self.write(requested, outcome);
                self.rig.tuning.configured(action.id, trial)
            }
            Task::Commit(revision) => {
                // Sometimes the next numbers are taken already.
                let stored = works.then_some(revision.number + self.now as u32 % 3);
                let stored = stored.ok_or_else(|| "disk full".to_owned());
                match tuning.committed(action.id, stored) {
                    Committed::TakeBack(action) => Some(action),
                    Committed::InEffect => {
                        assert!(works);
                        None
                    }
                    Committed::Ignored => {
                        assert!(self.stopped);
                        None
                    }
                }
            }
            Task::Resume => {
                let result = works.then_some(()).ok_or_else(|| "no images".to_owned());
                tuning.resumed(action.id, result);
                None
            }
            Task::Restart if works => {
                self.history = self.hardware.clone();
                tuning.waiting_for_input(action.id);
                self.admission = tuning.ready(action.id, HostNanos(self.now));
                assert_eq!(self.admission, !self.stopped);
                None
            }
            Task::Restart => {
                tuning.restart_failed(action.id, "no images".into());
                None
            }
            Task::Save(_) | Task::Reload => unreachable!("files have their own place"),
        };
        self.ended.push(action);
        self.open = next;
    }

    fn check(&mut self) {
        let tuning = &self.rig.tuning;
        let current = tuning.current();
        let applied = current.applied.tuned_values();
        // A number never gets a second meaning.
        let known = self
            .revisions
            .entry(current.number)
            .or_insert(applied.clone());
        assert_eq!(*known, applied);

        let allowed = tuning.may_record(HostNanos(self.now + 1));
        assert_eq!(allowed.is_ok(), self.admission, "{allowed:?}");
        if let Ok(revision) = allowed {
            assert_eq!(revision, current.number);
            assert_eq!(self.hardware.as_ref(), Some(&applied));
            assert_eq!(self.history.as_ref(), Some(&applied));
        }
        let status = tuning.status();
        assert!(self.stopped || (status.phase == Phase::Locked) == allowed.is_ok());
        if status.cameras == CameraState::Verified && self.open.is_none() {
            assert_eq!(self.hardware.as_ref(), Some(&applied), "{status:?}");
        }
    }

    /// What an operator with a new tab does, if everything works from now on.
    fn go_on(&mut self) {
        self.finish_everything();
        self.step(Step::TakeOver(0));
        if self.rig.tuning.status().phase != Phase::Unlocked {
            self.request(Request::Unlock);
        }
        self.request(Request::Discard);
        if self.rig.tuning.status().cameras != CameraState::Verified {
            self.request(Request::Apply);
        }
        self.request(Request::Lock);
        assert!(self.admission);
    }

    fn request(&mut self, request: Request) {
        let accepted = self.sent_now(request.clone());
        assert!(accepted, "{request:?} in {:?}", self.rig.tuning.status());
        self.finish_everything();
    }

    fn sent_now(&mut self, request: Request) -> bool {
        let (lease, _) = *self.tabs[0].seen.last().unwrap();
        let version = self.rig.tuning.status().version;
        self.send(
            0,
            Command::InControl {
                lease,
                version,
                request,
            },
        )
    }

    fn finish_everything(&mut self) {
        self.step(Step::File(true));
        self.step(Step::Recover(Outcome::Works));
        while self.open.is_some() {
            self.step(Step::Work(Outcome::Works));
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig { max_shrink_iters: 5000, ..ProptestConfig::default() })]

    #[test]
    fn recording_is_allowed_only_with_verified_settings_and_the_operator_can_always_go_on(
        steps in proptest::collection::vec(step(), 1..200),
        stop_at in proptest::option::weighted(0.2, 0..200_usize),
    ) {
        let mut world = World::new();
        for (index, step) in steps.into_iter().enumerate() {
            if stop_at == Some(index) {
                world.step(Step::Stop);
            }
            world.step(step);
        }
        if !world.stopped {
            world.go_on();
        }
    }
}
