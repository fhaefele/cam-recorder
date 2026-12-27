//! Random sequences of commands, delays, faults and vanished tabs.
//!
//! [`World`] holds what is really true: which settings the cameras have and since when
//! the history holds only their images. The rule is that recording is allowed only if
//! those are the settings of the current revision.

use std::{collections::BTreeMap, rc::Rc};

use cam_recorder_config::{RequestedSession, TunedValues};
use cam_recorder_events::HostNanos;
use cam_recorder_model::CameraName::{self, *};
use cam_recorder_tuning::{
    Action, CameraAction, CameraField, CameraState, CameraTask, Command, Committed, Field,
    FileContent, FileProblem, FileState, LastingAction, LastingTask, Lease, NoReport, NotStarted,
    Phase, RecoveryId, RefusalReason, Request, Status, SuggestionKind, Trial, Version,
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
    /// Sent now or with what the tab knew some time ago, like a request.
    TakeOver(usize, usize),
    Claim(usize),
    /// A command arrives a second time.
    Repeat(usize),
    /// The hardware does the open task.
    Work(Outcome),
    /// The open work that does not need the cameras ends.
    Finish(FileOutcome),
    /// The session does not wait any longer for the session file.
    Overdue,
    /// The work with the file that nobody waited for ends after all.
    HangingEnds(FileOutcome),
    /// The result of one of the last tasks arrives again.
    LateResult(usize),
    /// Everything that an earlier run of the recorder left behind arrives.
    EarlierRun,
    Lose,
    /// The cameras are opened again, but the result does not arrive yet.
    Open(Outcome),
    /// One of the last results of [`Self::Open`] arrives, perhaps not for the first time
    /// and not in their order.
    Recovered(usize),
    Stop,
}

#[derive(Clone, Copy, Debug)]
enum FileOutcome {
    Works,
    NotSynced,
    /// Nothing was changed.
    Fails,
    /// The answer is lost after the file was replaced, or before.
    Lost {
        is_replaced: bool,
    },
}

#[derive(Clone, Copy, Debug)]
enum Outcome {
    Works,
    /// A camera refuses, and others were changed already.
    OneFails(CameraName),
    /// A camera reads back with other settings.
    OneDiffers(CameraName),
    /// Everything works, but there is a report of a camera that nobody asked for, with
    /// the identifier of this one and other settings.
    Foreign(CameraName),
    /// The settings were written, but nothing can be read back.
    Silent,
    /// Nothing was done.
    NotStarted,
}

fn outcome() -> impl Strategy<Value = Outcome> {
    let camera = || select(&[Camera1, Camera2, Camera4][..]);
    prop_oneof![
        12 => Just(Outcome::Works),
        1 => camera().prop_map(Outcome::OneFails),
        1 => camera().prop_map(Outcome::OneDiffers),
        1 => camera().prop_map(Outcome::Foreign),
        1 => Just(Outcome::Silent),
        1 => Just(Outcome::NotStarted),
    ]
}

fn file_outcome() -> impl Strategy<Value = FileOutcome> {
    prop_oneof![
        6 => Just(FileOutcome::Works),
        1 => Just(FileOutcome::NotSynced),
        1 => Just(FileOutcome::Fails),
        2 => any::<bool>().prop_map(|is_replaced| FileOutcome::Lost { is_replaced }),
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
        2 => Just(Request::EditRegion(Camera2)),
        2 => Just(Request::EndRegionEdit),
        6 => Just(Request::Apply),
        4 => Just(Request::Lock),
        2 => Just(Request::Discard),
        1 => Just(Request::Copy(Camera2, CameraField::ExposureTime)),
        1 => Just(Request::Reset(Field::FrameRate)),
        1 => select(kinds.to_vec()).prop_map(Request::UseSuggestion),
        2 => Just(Request::Save),
        1 => Just(Request::Reload),
        1 => Just(Request::Release),
    ]
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        24 => request().prop_map(|request| Step::Send { tab: None, request, age: 0 }),
        4 => (0..2_usize, request(), 0..4_usize)
            .prop_map(|(tab, request, age)| Step::Send { tab: Some(tab), request, age }),
        2 => (0..2_usize, 0..3_usize).prop_map(|(tab, age)| Step::TakeOver(tab, age)),
        1 => (0..2_usize).prop_map(Step::Claim),
        1 => (0..20_usize).prop_map(Step::Repeat),
        24 => outcome().prop_map(Step::Work),
        8 => file_outcome().prop_map(Step::Finish),
        2 => Just(Step::Overdue),
        1 => file_outcome().prop_map(Step::HangingEnds),
        2 => (0..5_usize).prop_map(Step::LateResult),
        1 => Just(Step::EarlierRun),
        2 => Just(Step::Lose),
        4 => outcome().prop_map(Step::Open),
        5 => (0..3_usize).prop_map(Step::Recovered),
    ]
}

/// The settings that the cameras and the board have after they reported this. It is
/// independent of what the crate makes of the reports.
fn on_the_hardware(requested: &RequestedSession, trial: &mut Trial) -> TunedValues {
    let mut values = requested.tuned_values();
    values.frame_rate_hz = trial.trigger.as_ref().unwrap().frame_rate_hz;
    for (name, camera) in &mut values.cameras {
        let own = &report(trial, *name).readback.settings;
        camera.readout_region = own.readout_region.to_array().map(|pixels| pixels as f64);
        camera.exposure_time_us = own.exposure_time_us;
        camera.gain_db = own.gain_db;
        camera.black_level = own.black_level;
        camera.gamma = own.gamma;
        camera.reverse_horizontal = own.reverse_horizontal;
        camera.reverse_vertical = own.reverse_vertical;
    }
    values
}

/// A tab with every lease and version that it ever saw, the newest last.
#[derive(Default)]
struct Tab {
    seen: Vec<(Lease, Version)>,
}

/// What another run left behind, with the same numbers as in this one.
struct Earlier {
    actions: Vec<Action>,
    recoveries: Vec<RecoveryId>,
}

impl Earlier {
    fn new() -> Self {
        let mut earlier = Self {
            actions: Vec::new(),
            recoveries: Vec::new(),
        };
        // Each kind of action has the odd numbers in one run and the even ones in another.
        for is_shifted in [false, true] {
            let (mut rig, start) = Rig::starting_as(OLD_RUN);
            earlier.actions.push(Action::Cameras(start));
            rig.take_over(TAB);
            if is_shifted {
                let recovery = rig.lose();
                let restart = rig.recover(recovery).unwrap();
                assert!(rig.tuning.ready(restart.id, HostNanos(1)));
                earlier.recoveries.extend((0..99).map(|_| rig.lose()));
                let recovery = rig.lose();
                earlier
                    .actions
                    .extend(rig.recover(recovery).map(Action::Cameras));
            }
            for _ in 0..100 {
                let drain = rig.begin_lasting(Request::Unlock);
                assert!(rig.tuning.drained(drain.id));
                let restart = rig.begin(Request::Lock);
                earlier.actions.push(Action::Lasting(drain));
                earlier.actions.push(Action::Cameras(restart));
            }
        }
        earlier
    }
}

thread_local! {
    static EARLIER: Rc<Earlier> = Rc::new(Earlier::new());
}

struct World {
    rig: Rig,
    /// After the last step.
    status: Status,
    now: u64,
    /// The settings of the cameras, or `None` if they are mixed.
    hardware: Option<TunedValues>,
    /// Since when the history holds only images with these settings.
    history: Option<TunedValues>,
    open: Option<CameraAction>,
    /// Images that go on until new settings are really written.
    behind: Option<CameraAction>,
    lasting: Option<LastingAction>,
    /// Work with the session file that nobody waits for any more.
    hanging: Option<LastingAction>,
    /// What the session file really says.
    file: TunedValues,
    /// Whether the disk confirmed that.
    is_file_synced: bool,
    /// The cameras have to be opened again.
    lost: Option<RecoveryId>,
    /// The result of this attempt was not reported yet.
    awaited: Option<RecoveryId>,
    recoveries: Vec<(RecoveryId, Trial)>,
    ended: Vec<Action>,
    earlier: Rc<Earlier>,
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
            status: rig.tuning.status(),
            rig,
            now: 100,
            hardware: Some(applied.clone()),
            file: applied,
            is_file_synced: true,
            hanging: None,
            history: None,
            open: Some(action),
            behind: None,
            lasting: None,
            lost: None,
            awaited: None,
            recoveries: Vec::new(),
            ended: Vec::new(),
            earlier: EARLIER.with(Rc::clone),
            tabs: Default::default(),
            sent: Vec::new(),
            admission: false,
            stopped: false,
            revisions: BTreeMap::new(),
        }
    }

    fn step(&mut self, step: Step) {
        self.now += 10;
        let before = self.status.clone();
        match step {
            Step::Send { tab, request, age } => {
                let controller = before.controller.clone();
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
                let newest = before.version;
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
            Step::TakeOver(tab, age) => {
                let first = Version {
                    run: RUN,
                    number: 0,
                };
                let version = if age == 0 {
                    before.version
                } else {
                    let seen = &self.tabs[tab].seen;
                    seen.iter()
                        .rev()
                        .nth(age - 1)
                        .map_or(first, |(_, version)| *version)
                };
                let accepted = self.send(tab, Command::TakeOver { version });
                assert_eq!(accepted, version == before.version && !self.stopped);
            }
            Step::Claim(tab) => {
                let free = before
                    .controller
                    .as_deref()
                    .is_none_or(|other| other == TABS[tab]);
                let version = before.version;
                let accepted = self.send(tab, Command::Claim { version });
                assert_eq!(accepted, free && !self.stopped);
            }
            Step::Repeat(which) => {
                if let Some((tab, id, command)) = self.sent.get(which).cloned() {
                    let handled = self.rig.tuning.command(TABS[tab], &id, command);
                    assert_eq!(handled.action, None);
                    handled.reply.unwrap();
                    assert_eq!(self.rig.tuning.status(), before);
                }
            }
            Step::Work(outcome) => self.work(outcome),
            Step::Finish(outcome) => {
                if let Some(action) = self.lasting.take() {
                    if action.task == LastingTask::Drain {
                        let unlocked = self.rig.tuning.drained(action.id);
                        assert_eq!(unlocked, !self.stopped);
                        self.ended.push(Action::Lasting(action));
                    } else {
                        self.use_file(action, outcome);
                    }
                }
            }
            Step::Overdue => {
                if let Some(action) = self.lasting.take_if(|now| now.task != LastingTask::Drain) {
                    let reason = "no answer".to_owned();
                    self.rig.tuning.file_overdue(action.id, reason);
                    assert!(self.hanging.replace(action).is_none());
                }
            }
            Step::HangingEnds(outcome) => {
                if let Some(action) = self.hanging.take() {
                    let draft = self.status.draft.clone();
                    self.use_file(action, outcome);
                    assert_eq!(self.rig.tuning.status().draft, draft);
                }
            }
            Step::LateResult(which) => {
                if let Some(action) = self.ended.iter().rev().nth(which) {
                    end_every_way(&mut self.rig.tuning, action);
                    assert_eq!(self.rig.tuning.status(), before);
                }
            }
            Step::EarlierRun => {
                let earlier = Rc::clone(&self.earlier);
                let tuning = &mut self.rig.tuning;
                let requested = session();
                let trial = trial(&requested);
                for action in &earlier.actions {
                    end_with(tuning, action, &requested, &trial);
                }
                for id in &earlier.recoveries {
                    assert_eq!(tuning.recovered(*id, &trial), None);
                }
                let version = Version {
                    run: OLD_RUN,
                    ..before.version
                };
                let late = tuning.command(TABS[0], "late", Command::TakeOver { version });
                assert_eq!(late.reply.unwrap_err().reason, RefusalReason::OtherRun);
                assert_eq!(tuning.status(), before);
            }
            Step::Lose => {
                self.lost = self.rig.tuning.cameras_lost("a cable");
                assert_eq!(self.lost.is_none(), self.stopped);
                self.awaited = None;
                self.hardware = None;
                self.history = None;
                self.admission = false;
                let given_up = self.open.take().into_iter().chain(self.behind.take());
                self.ended.extend(given_up.map(Action::Cameras));
            }
            Step::Open(outcome) => {
                if let Some(id) = self.lost.take() {
                    let requested = self.rig.tuning.current().requested.clone();
                    let trial = self.write(&requested, outcome);
                    let trial = trial.unwrap_or_else(|NotStarted(reason)| Trial::unknown(reason));
                    self.recoveries.push((id, trial));
                    self.awaited = Some(id);
                }
            }
            Step::Recovered(which) => {
                if let Some((id, trial)) = self.recoveries.iter().rev().nth(which) {
                    let action = self.rig.tuning.recovered(*id, trial);
                    if self.stopped || self.awaited.take_if(|awaited| awaited == id).is_none() {
                        assert_eq!(action, None);
                        assert_eq!(self.rig.tuning.status(), before);
                    } else if let Some(action) = action {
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
        let after = self.rig.tuning.status();
        if after.version.number <= before.version.number {
            // A page that knows this version does not look again.
            assert_eq!(after, before);
        }
        self.status = after;
        self.check();
    }

    /// Returns whether the command was accepted.
    fn send(&mut self, tab: usize, command: Command) -> bool {
        let before = self.status.clone();
        let controls = before.controller.as_deref() == Some(TABS[tab]);
        let id = self.rig.next_id();
        let handled = self.rig.tuning.command(TABS[tab], &id, command.clone());
        let reply = match handled.reply {
            Ok(reply) => reply,
            Err(refusal) => {
                assert_eq!(handled.action, None);
                assert_eq!(self.rig.tuning.status(), before);
                assert_eq!(refusal.version, before.version);
                let needs_control = matches!(command, Command::InControl { .. });
                assert!(
                    controls || !needs_control || refusal.reason == RefusalReason::NotInControl
                );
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
                // The images go on, but do not lead to a recording any more.
            }
        }
        if self.sent.len() < 20 {
            self.sent.push((tab, id, command));
        }
        match handled.action {
            Some(Action::Lasting(action)) => {
                // An old save that hangs would replace a newer one.
                assert!(action.task == LastingTask::Drain || self.hanging.is_none());
                assert_eq!(self.lasting.replace(action), None);
            }
            Some(Action::Cameras(action)) => {
                // Only images can still be open here.
                let old = self.open.replace(action);
                assert!(
                    old.as_ref()
                        .is_none_or(|old| old.task == CameraTask::Restart)
                );
                self.behind = old;
                self.end_behind(|task| matches!(task, CameraTask::Configure(_)));
            }
            None => {}
        }
        true
    }

    /// Ends the images from before the open action, unless it keeps them for now.
    fn end_behind(&mut self, keeps: impl FnOnce(&CameraTask) -> bool) {
        if !self.open.as_ref().is_some_and(|action| keeps(&action.task)) {
            self.ended.extend(self.behind.take().map(Action::Cameras));
        }
    }

    /// Writes or reads the session file.
    fn use_file(&mut self, action: LastingAction, outcome: FileOutcome) {
        // A save looks at the file first and leaves one alone that it does not know.
        let is_foreign = action.task != LastingTask::Reload && self.status.saved != self.file;
        let is_replaced = match outcome {
            _ if is_foreign => false,
            FileOutcome::Works | FileOutcome::NotSynced => true,
            FileOutcome::Fails => false,
            FileOutcome::Lost { is_replaced } => is_replaced,
        };
        match &action.task {
            LastingTask::Save(applied) if is_replaced => {
                self.file = applied.tuned_values();
                self.is_file_synced = matches!(outcome, FileOutcome::Works);
            }
            // Somebody else changed the file before it was read.
            LastingTask::Reload if self.now.is_multiple_of(3) => {
                self.file = changed(|values| camera(values, Camera1).gain_db = 40.0);
            }
            LastingTask::Reload => self.file = session().tuned_values(),
            _ => {}
        }
        let content = FileContent {
            settings: session().with_tuned_values(&self.file).unwrap(),
            not_synced: matches!(outcome, FileOutcome::NotSynced).then(|| "disk failed".into()),
        };
        let result = match outcome {
            _ if is_foreign => Err(FileProblem::Unknown("another content".into())),
            FileOutcome::Works | FileOutcome::NotSynced => Ok(content),
            FileOutcome::Fails if action.task != LastingTask::Reload => {
                Err(FileProblem::AsKnown("no access".into()))
            }
            _ => Err(FileProblem::Unknown("no answer".into())),
        };
        self.rig.tuning.file_done(action.id, result);
        self.ended.push(Action::Lasting(action));
    }

    /// Writes settings to the cameras and reads them back.
    fn write(
        &mut self,
        requested: &RequestedSession,
        outcome: Outcome,
    ) -> Result<Trial, NotStarted> {
        let mut trial = trial(requested);
        let taken = Some(on_the_hardware(requested, &mut trial));
        match outcome {
            Outcome::NotStarted => return Err(NotStarted("too little memory".into())),
            Outcome::Works => self.hardware = taken,
            Outcome::OneFails(name) => {
                self.hardware = None;
                let refused = NoReport::Failed("refused".into());
                trial.cameras.insert(name, Err(refused));
            }
            Outcome::Foreign(name) => {
                self.hardware = taken;
                let mut extra = report(&mut trial, name).clone();
                extra.readback.settings.gain_db += 1.0;
                trial.cameras.insert(Camera3, Ok(extra));
            }
            Outcome::Silent => {
                self.hardware = taken;
                trial = Trial::unknown("the connection broke");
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
            CameraTask::Configure(requested) => {
                let trial = self.write(requested, outcome);
                let started = trial.is_ok();
                let next = self.rig.tuning.configured(action.id, trial);
                if started {
                    self.ended.extend(self.behind.take().map(Action::Cameras));
                }
                next.or(self.behind.take())
            }
            CameraTask::Preview { settings, .. } => {
                assert_eq!(self.hardware, Some(settings.tuned_values()));
                let result = works.then_some(()).ok_or_else(|| "no preview".to_owned());
                tuning.preview_started(action.id, result)
            }
            CameraTask::Commit(revision) => {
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
            CameraTask::Resume => {
                let result = works.then_some(()).ok_or_else(|| "no images".to_owned());
                tuning.resumed(action.id, result);
                None
            }
            CameraTask::Restart if works => {
                self.history = self.hardware.clone();
                tuning.waiting_for_input(action.id);
                let locking = tuning.status().phase == Phase::Locking;
                self.admission = tuning.ready(action.id, HostNanos(self.now));
                assert_eq!(self.admission, locking);
                None
            }
            CameraTask::Restart => {
                let waits = !self.stopped && tuning.status().phase == Phase::Locking;
                let fault = tuning.restart_failed(action.id, "no images".into());
                let status = tuning.status();
                assert!(self.stopped || status.cameras != CameraState::Verified);
                // Either the recorder tries again or an operator can go on.
                assert_eq!(fault, waits && status.phase == Phase::Locking);
                None
            }
        };
        self.ended.push(Action::Cameras(action));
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
        let status = &self.status;
        if !matches!(status.file, FileState::Unknown(_)) {
            assert_eq!(status.saved, self.file);
        }
        assert!(status.has_unsaved_changes || self.file == applied);
        assert!(status.file != FileState::Known || self.is_file_synced);
        assert!(self.stopped || (status.phase == Phase::Locked) == allowed.is_ok());
        if status.cameras == CameraState::Verified && self.open.is_none() {
            assert_eq!(self.hardware.as_ref(), Some(&applied), "{status:?}");
        }
    }

    /// What an operator with a new tab does, if everything works from now on.
    fn go_on(&mut self) {
        self.finish_everything();
        // Without an operator, the recorder comes back after the next fault.
        if self.status.phase != Phase::Unlocked {
            self.step(Step::Lose);
            self.finish_everything();
            assert!(self.admission);
        }
        self.step(Step::TakeOver(0, 0));
        if self.status.phase != Phase::Unlocked {
            self.request(Request::Unlock);
        }
        if matches!(self.status.cameras, CameraState::Previewing(_)) {
            self.request(Request::EndRegionEdit);
        }
        self.request(Request::Discard);
        if self.status.cameras != CameraState::Verified {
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
        let version = self.status.version;
        let command = Command::InControl {
            lease,
            version,
            request,
        };
        let accepted = self.send(0, command);
        self.status = self.rig.tuning.status();
        accepted
    }

    fn finish_everything(&mut self) {
        self.step(Step::Finish(FileOutcome::Works));
        self.step(Step::Open(Outcome::Works));
        self.step(Step::Recovered(0));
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
