//! Who may do what in which phase, and every way out of a phase.

use cam_recorder_config::RequestedSession;
use cam_recorder_events::{HostNanos, RejectionReason};
use cam_recorder_model::CameraName::*;
use cam_recorder_tuning::{
    Action, ApplyResult, CameraAction, CameraField, CameraOutcome, CameraState, CameraTask,
    Command, Committed, Field, FileContent, FileProblem, FileState, LastingTask, NoReport,
    NotStarted, OperationState, Phase, RefusalReason, Request, SuggestionKind, Trial, Tuning,
    Version, changes,
};

use crate::support::*;

#[test]
fn a_change_is_recorded_only_after_it_was_confirmed_and_locked() {
    let mut rig = Rig::armed();
    assert_eq!(rig.tuning.may_record(HostNanos(1001)), Ok(0));

    // Recording is locked out at once, not only after the last recording is finished.
    let drain = rig.begin_lasting(Request::Unlock);
    assert_eq!(
        rig.tuning.may_record(HostNanos(2000)),
        Err(RejectionReason::Tuning)
    );
    assert_eq!(rig.tuning.status().phase, Phase::Draining);
    assert!(rig.tuning.drained(drain.id));

    rig.stage(|values| camera(values, Camera2).exposure_time_us = 4500.75);
    assert!(rig.tuning.status().has_unapplied_changes);
    let configure = rig.begin(Request::Apply);
    assert_eq!(
        settings_to_write(&configure).tuned_values(),
        rig.tuning.status().draft
    );
    assert_eq!(rig.tuning.status().phase, Phase::Applying);
    let commit = rig.configure(configure, |_| ()).unwrap();
    // Nothing counts before the settings are stored.
    assert_eq!(rig.tuning.current().number, 0);
    assert_eq!(rig.tuning.committed(commit.id, Ok(3)), Committed::InEffect);
    let status = rig.tuning.status();
    assert_eq!((status.revision, status.phase), (3, Phase::Unlocked));
    // This is what the camera has, not what was asked for.
    assert_eq!(status.applied.cameras[&Camera2].exposure_time_us, 4500.5);
    assert_eq!(status.draft, status.applied);
    assert!(!rig.can_record());

    let restart = rig.begin(Request::Lock);
    assert_eq!(restart.task, CameraTask::Restart);
    assert_eq!(
        rig.tuning.may_record(HostNanos(4000)),
        Err(RejectionReason::Tuning)
    );
    let before = rig.tuning.status().version;
    rig.tuning.waiting_for_input(restart.id);
    let status = rig.tuning.status();
    assert!(status.waiting_for_input && status.version != before);
    assert!(rig.tuning.ready(restart.id, HostNanos(5000)));
    // A key from before that does not count, even if it is noticed later.
    assert_eq!(
        rig.tuning.may_record(HostNanos(4999)),
        Err(RejectionReason::NotArmed)
    );
    assert_eq!(rig.tuning.may_record(HostNanos(5001)), Ok(3));
}

#[test]
fn a_recorder_that_starts_is_not_armed_before_its_history_is_full() {
    let (mut rig, restart) = Rig::starting();
    let refused = Err(RejectionReason::NotArmed);
    assert_eq!(rig.tuning.may_record(HostNanos(50)), refused);
    assert!(rig.tuning.ready(restart.id, HostNanos(60)));
    assert_eq!(rig.tuning.may_record(HostNanos(60)), refused);
    assert_eq!(rig.tuning.may_record(HostNanos(61)), Ok(0));
}

#[test]
fn a_delayed_command_of_a_former_controller_is_refused() {
    let mut rig = Rig::unlocked();
    rig.stage(|values| values.frame_rate_hz = 80.0);
    let delayed = [
        Request::Apply,
        Request::Discard,
        Request::Lock,
        Request::Release,
    ]
    .map(|request| rig.in_control(request));
    let claim = send_claim(&mut rig, "tab-b", "b-1", |version| Command::Claim {
        version,
    });
    assert_eq!(
        claim.reply.unwrap_err().reason,
        RefusalReason::OtherController
    );

    rig.take_over("tab-b");
    let before = rig.tuning.status();
    // The same tab identifies itself, but its lease is gone.
    for (number, command) in delayed.into_iter().enumerate() {
        let handled = rig.tuning.command(TAB, &format!("late-{number}"), command);
        assert_eq!(
            handled.reply.unwrap_err().reason,
            RefusalReason::NotInControl
        );
        assert_eq!(handled.action, None);
    }
    // Knowing the new lease does not help another tab.
    assert_eq!(rig.refused(Request::Apply), RefusalReason::NotInControl);
    assert_eq!(rig.tuning.status(), before);
    // Nor does it help that the first tab got control back in the meantime.
    let old_lease = rig.lease;
    rig.take_over(TAB);
    rig.take_over("tab-b");
    rig.take_over(TAB);
    rig.lease = old_lease;
    assert_eq!(rig.refused(Request::Apply), RefusalReason::NotInControl);
    // The draft is that of the recorder and survives the change.
    assert_eq!(before.draft.frame_rate_hz, 80.0);
}

#[test]
fn a_command_for_an_older_state_is_refused() {
    let mut rig = Rig::unlocked();
    rig.stage(|values| values.frame_rate_hz = 80.0);
    let old_apply = rig.in_control(Request::Apply);
    rig.stage(|values| values.frame_rate_hz = 60.0);
    let old_discard = rig.in_control(Request::Discard);
    rig.apply();
    let before = rig.tuning.status();
    for (id, command) in [("late-1", old_apply), ("late-2", old_discard)] {
        let handled = rig.tuning.command(TAB, id, command);
        assert_eq!(
            handled.reply.unwrap_err().reason,
            RefusalReason::OutdatedVersion
        );
        assert_eq!(handled.action, None);
    }
    assert_eq!(rig.tuning.status(), before);
}

#[test]
fn a_repeated_command_gets_the_same_reply_and_does_nothing_again() {
    let mut rig = Rig::armed();
    let unlock = rig.in_control(Request::Unlock);
    let first = rig.tuning.command(TAB, "x", unlock.clone());
    let Some(Action::Lasting(drain)) = first.action else {
        panic!("no work");
    };
    assert!(rig.tuning.drained(drain.id));
    let before = rig.tuning.status();
    let again = rig.tuning.command(TAB, "x", unlock.clone());
    assert_eq!((again.reply, again.action), (first.reply, None));
    // The identifier is that of one tab and one command.
    let other = rig.tuning.command("tab-b", "x", unlock);
    assert_eq!(other.reply.unwrap_err().reason, RefusalReason::NotInControl);
    let reused = rig.in_control(Request::Lock);
    let reused = rig.tuning.command(TAB, "x", reused);
    assert_eq!(
        reused.reply.unwrap_err().reason,
        RefusalReason::ReusedOperation
    );
    assert_eq!(rig.tuning.status(), before);
}

#[test]
fn another_tab_can_go_on_where_one_vanished() {
    let mut rig = Rig::armed();
    let drain = rig.begin_lasting(Request::Unlock);
    // The first tab is closed here. The recorder finishes what it began.
    rig.take_over("tab-b");
    assert!(rig.tuning.drained(drain.id));
    assert_eq!(rig.tuning.status().phase, Phase::Unlocked);
    rig.take_over(TAB);
    rig.stage(|values| values.frame_rate_hz = 80.0);
    let configure = rig.begin(Request::Apply);
    rig.take_over("tab-b");
    let commit = rig.configure(configure, |_| ()).unwrap();
    assert_eq!(rig.tuning.committed(commit.id, Ok(1)), Committed::InEffect);
    assert_eq!(
        rig.tuning.status().operation.unwrap().state,
        OperationState::Complete
    );

    // A tab that gives up control leaves everything else.
    rig.take_over(TAB);
    rig.accept(Request::Release);
    assert_eq!(rig.tuning.status().controller, None);
    assert_eq!(rig.refused(Request::Lock), RefusalReason::NotInControl);
    let claim = send_claim(&mut rig, "tab-c", "c-1", |version| Command::Claim {
        version,
    });
    assert!(claim.reply.unwrap().lease.is_some());
}

#[test]
fn locking_with_unapplied_changes_is_refused() {
    let mut rig = Rig::unlocked();
    rig.stage(|values| camera(values, Camera4).reverse_vertical = true);
    for request in [Request::Lock, Request::Save, Request::Reload] {
        assert_eq!(rig.refused(request), RefusalReason::UnappliedChanges);
    }
    rig.accept(Request::Discard);
    assert_eq!(rig.refused(Request::Apply), RefusalReason::NothingToApply);
    assert_eq!(rig.begin(Request::Lock).task, CameraTask::Restart);
}

#[test]
fn nothing_can_be_changed_while_the_settings_are_locked_or_in_use() {
    let edits = || {
        let values = changed(|values| values.frame_rate_hz = 80.0);
        [
            Request::Stage(values),
            Request::Copy(Camera1, CameraField::Gain),
            Request::Reset(Field::FrameRate),
            Request::Discard,
            Request::Apply,
            Request::Lock,
            Request::Save,
            Request::Reload,
        ]
    };
    let mut rig = Rig::armed();
    for request in edits() {
        assert_eq!(rig.refused(request), RefusalReason::NotUnlocked);
    }
    let _ = rig.begin_lasting(Request::Unlock);
    for request in edits().into_iter().chain([Request::Unlock]) {
        assert_eq!(rig.refused(request), RefusalReason::Busy);
    }
    let mut rig = Rig::unlocked();
    assert_eq!(rig.refused(Request::Unlock), RefusalReason::AlreadyUnlocked);
    let _ = rig.begin_lasting(Request::Save);
    for request in edits() {
        assert_eq!(rig.refused(request), RefusalReason::Busy);
    }
}

#[test]
fn a_draft_can_be_edited_field_by_field() {
    let mut rig = Rig::unlocked();
    rig.stage(|values| {
        values.frame_rate_hz = 80.0;
        camera(values, Camera2).gain_db = 9.5;
    });
    rig.accept(Request::Copy(Camera2, CameraField::Gain));
    rig.accept(Request::Reset(Field::Camera(Camera1, CameraField::Gain)));
    let draft = rig.tuning.status().draft;
    let gains: Vec<f64> = draft
        .cameras
        .values()
        .map(|camera| camera.gain_db)
        .collect();
    assert_eq!(gains, [6.0, 9.5, 9.5]);
    assert_eq!(draft.frame_rate_hz, 80.0);

    // A wrong value names its field and leaves the draft alone.
    let mut wrong = draft.clone();
    camera(&mut wrong, Camera4).gain_db = 24.5;
    let (reply, _) = rig.send(Request::Stage(wrong));
    let refusal = reply.unwrap_err();
    assert_eq!(refusal.reason, RefusalReason::InvalidSettings);
    assert_eq!(refusal.fields[0].field, "camera4.gain_db");
    assert_eq!(rig.tuning.status().draft, draft);
}

#[test]
fn settings_that_cannot_fit_are_refused_before_the_cameras_are_touched() {
    let mut rig = Rig::unlocked();
    rig.stage(|values| camera(values, Camera2).exposure_time_us = 9990.0);
    assert_eq!(rig.refused(Request::Apply), RefusalReason::InvalidSettings);
    assert_eq!(rig.tuning.status().cameras, CameraState::Verified);
    let conflict = rig.tuning.status().conflict.unwrap();
    assert_eq!(conflict.errors[0].field, "camera2.exposure_time_us");

    assert_eq!(
        rig.refused(Request::UseSuggestion(SuggestionKind::SmallerRegion)),
        RefusalReason::NoSuggestion
    );
    rig.accept(Request::UseSuggestion(SuggestionKind::LowerRate));
    assert_eq!(rig.tuning.status().conflict, None);
    rig.apply();
}

/// An Apply that failed after the cameras were changed: they get their old settings
/// back, and the operator sees those as the applied ones.
fn assert_restored(rig: &mut Rig, restore: CameraAction) {
    assert_eq!(settings_to_write(&restore), rig.tuning.current().requested);
    assert_eq!(rig.tuning.status().cameras, CameraState::Changing);
    assert!(!rig.can_record());
    let resume = rig.configure(restore, |_| ()).unwrap();
    assert_eq!(resume.task, CameraTask::Resume);
    rig.tuning.resumed(resume.id, Ok(()));
    let status = rig.tuning.status();
    assert_eq!(
        (status.phase, status.cameras),
        (Phase::Unlocked, CameraState::Verified)
    );
    assert_eq!(status.revision, 0);
    assert_eq!(status.applied, applied(&session()).tuned_values());
    assert!(status.has_unapplied_changes);
    assert!(matches!(
        status.operation.unwrap().state,
        OperationState::Failed(_)
    ));
    assert!(!rig.can_record());
}

#[test]
fn a_failed_apply_shows_which_camera_failed_and_takes_everything_back() {
    let mut rig = Rig::unlocked();
    rig.stage(|values| {
        for camera in values.cameras.values_mut() {
            camera.gamma = 0.75;
        }
    });
    let configure = rig.begin(Request::Apply);
    let restore = rig.configure(configure, |trial| {
        trial.cameras.insert(
            Camera2,
            Err(NoReport::Failed("the camera refused Gamma".into())),
        );
        trial.cameras.insert(Camera4, Err(NoReport::NotSet));
    });
    let report = rig.tuning.status().last_apply.unwrap();
    assert_eq!(report.changes.len(), 3);
    let ApplyResult::Rejected(rejected) = report.result else {
        panic!("{report:?}");
    };
    assert_eq!(
        rejected.cameras.into_values().collect::<Vec<_>>(),
        [
            CameraOutcome::Confirmed,
            CameraOutcome::Failed("the camera refused Gamma".into()),
            CameraOutcome::NotSet,
        ]
    );
    assert_restored(&mut rig, restore.unwrap());
    // The operator can go on from here.
    assert_eq!(rig.apply(), 1);
}

#[test]
fn settings_that_are_too_fast_are_taken_back_and_a_suggestion_helps() {
    let mut rig = Rig::unlocked();
    rig.stage(|values| {
        values.frame_rate_hz = 250.0;
        camera(values, Camera1).readout_region = [0.0, 0.0, 2448.0, 2048.0];
    });
    let configure = rig.begin(Request::Apply);
    let restore = rig.configure(configure, |_| ()).unwrap();
    assert_restored(&mut rig, restore);
    let conflict = rig.tuning.status().conflict.unwrap();
    let highest = conflict.highest_rate_hz.unwrap();
    assert!((212.6..212.7).contains(&highest));
    rig.accept(Request::UseSuggestion(SuggestionKind::SmallerRegion));
    assert_eq!(rig.tuning.status().draft.frame_rate_hz, 250.0);
    // A suggestion belongs to the settings that were tried.
    assert_eq!(rig.tuning.status().conflict, None);
    assert_eq!(rig.apply(), 1);
}

#[test]
fn a_conflict_is_forgotten_when_the_old_settings_are_confirmed() {
    let slow = |trial: &mut Trial| report(trial, Camera2).speed.link_hz = 50.0;
    // The current settings are applied again, because those of the cameras are unknown.
    let rejected = || {
        let mut rig = Rig::unlocked();
        let recovery = rig.lose();
        let silent = Trial::unknown("no camera");
        assert_eq!(rig.tuning.recovered(recovery, &silent), None);
        let configure = rig.begin(Request::Apply);
        let restore = rig.configure(configure, slow).unwrap();
        assert!(rig.tuning.status().conflict.is_some());
        (rig, restore)
    };
    let (mut rig, restore) = rejected();
    let resume = rig.configure(restore, |_| ()).unwrap();
    rig.tuning.resumed(resume.id, Ok(()));
    let status = rig.tuning.status();
    assert_eq!(status.cameras, CameraState::Verified);
    assert_eq!((status.draft, status.conflict), (status.applied, None));

    // Or after a fault. If the cameras are still slow, the conflict stays.
    let (mut rig, restore) = rejected();
    assert_eq!(rig.configure(restore, slow), None);
    assert!(rig.tuning.status().conflict.is_some());
    let recovery = rig.lose();
    assert!(rig.recover(recovery).is_some());
    assert_eq!(rig.tuning.status().conflict, None);

    // This proves nothing about other settings.
    let mut rig = rig_with_change();
    let configure = rig.begin(Request::Apply);
    let restore = rig.configure(configure, slow).unwrap();
    assert_restored(&mut rig, restore);
    assert!(rig.tuning.status().conflict.is_some());
}

#[test]
fn a_lower_rate_is_lower_than_the_requested_one_although_the_board_rounds_up() {
    let mut rig = rig_with_change();
    let configure = rig.begin(Request::Apply);
    let restore = rig.configure(configure, |trial| {
        trial.trigger.as_mut().unwrap().frame_rate_hz = 80.0625;
        trial.board_hz = Some(80.05);
    });
    assert_restored(&mut rig, restore.unwrap());
    rig.accept(Request::UseSuggestion(SuggestionKind::LowerRate));
    // 80.05 Hz * 80 / 80.0625
    assert_eq!(rig.tuning.status().draft.frame_rate_hz, 79.98);
}

#[test]
fn a_conflict_is_forgotten_when_the_same_settings_work() {
    let mut rig = rig_with_change();
    let configure = rig.begin(Request::Apply);
    let restore = rig.configure(configure, |trial| {
        report(trial, Camera2).speed.link_hz = 50.0;
    });
    assert_restored(&mut rig, restore.unwrap());
    assert!(rig.tuning.status().conflict.is_some());
    assert_eq!(rig.apply(), 1);
    assert_eq!(rig.tuning.status().conflict, None);
}

#[test]
fn settings_that_cannot_be_stored_are_taken_back() {
    // The same number again would give one revision two meanings.
    for stored in [Err("disk full".to_owned()), Ok(0)] {
        let mut rig = Rig::unlocked();
        rig.stage(|values| values.frame_rate_hz = 80.0);
        let configure = rig.begin(Request::Apply);
        let commit = rig.configure(configure, |_| ()).unwrap();
        let Committed::TakeBack(restore) = rig.tuning.committed(commit.id, stored) else {
            panic!("not taken back");
        };
        assert_restored(&mut rig, restore);
    }
}

#[test]
fn an_apply_that_did_not_begin_leaves_the_cameras_running() {
    let mut rig = Rig::unlocked();
    rig.stage(|values| values.frame_rate_hz = 80.0);
    let configure = rig.begin(Request::Apply);
    let next = rig
        .tuning
        .configured(configure.id, Err(NotStarted("too little memory".into())));
    assert_eq!(next, None);
    let status = rig.tuning.status();
    assert_eq!(
        (status.phase, status.cameras),
        (Phase::Unlocked, CameraState::Verified)
    );
    assert_eq!(
        status.last_apply.unwrap().result,
        ApplyResult::NotStarted("too little memory".into())
    );
    rig.accept(Request::Discard);
    assert_eq!(rig.begin(Request::Lock).task, CameraTask::Restart);
}

#[test]
fn cameras_whose_settings_are_unknown_need_an_apply() {
    type Failure = fn(&mut Rig);
    let failures: [Failure; 5] = [
        |rig| {
            let restore = fail_an_apply(rig);
            let next = rig.configure(restore, |trial| {
                report(trial, Camera4).readback.settings.gain_db = 3.0;
            });
            assert_eq!(next, None);
        },
        |rig| {
            // Close enough for new settings, but these must be exactly the old ones.
            let restore = fail_an_apply(rig);
            let next = rig.configure(restore, |trial| {
                report(trial, Camera4).readback.settings.exposure_time_us = 2999.5;
            });
            assert_eq!(next, None);
        },
        |rig| {
            let restore = fail_an_apply(rig);
            let resume = rig.configure(restore, |_| ()).unwrap();
            rig.tuning.resumed(resume.id, Err("no images".into()));
        },
        |rig| {
            let restart = rig.begin(Request::Lock);
            assert!(!rig.tuning.restart_failed(restart.id, "no images".into()));
        },
        |rig| {
            let recovery = rig.lose();
            let trial = Trial::unknown("no camera");
            assert_eq!(rig.tuning.recovered(recovery, &trial), None);
        },
    ];
    for fail in failures {
        let mut rig = Rig::unlocked();
        fail(&mut rig);
        let status = rig.tuning.status();
        assert_eq!(status.phase, Phase::Unlocked);
        assert!(matches!(status.cameras, CameraState::Unverified(_)));
        assert_eq!(status.applied, applied(&session()).tuned_values());
        rig.accept(Request::Discard);
        assert_eq!(rig.refused(Request::Lock), RefusalReason::NotVerified);
        assert!(!rig.can_record());
        // The same settings can be applied again without a change.
        assert_eq!(rig.apply(), 1);
        let restart = rig.begin(Request::Lock);
        assert!(rig.tuning.ready(restart.id, HostNanos(9000)));
        assert_eq!(rig.tuning.may_record(HostNanos(9001)), Ok(1));
    }
}

fn fail_an_apply(rig: &mut Rig) -> CameraAction {
    rig.stage(|values| values.frame_rate_hz = 80.0);
    let configure = rig.begin(Request::Apply);
    let restore = rig.configure(configure, |trial| trial.trigger = Err("gone".into()));
    restore.unwrap()
}

#[test]
fn a_camera_fault_locks_recording_out_until_the_same_settings_are_back() {
    let mut rig = Rig::armed();
    let recovery = rig.lose();
    assert_eq!(
        rig.tuning.may_record(HostNanos(3000)),
        Err(RejectionReason::NotArmed)
    );
    let restart = rig.recover(recovery).unwrap();
    assert_eq!(restart.task, CameraTask::Restart);
    assert!(!rig.can_record());
    assert!(rig.tuning.ready(restart.id, HostNanos(4000)));
    assert_eq!(rig.tuning.may_record(HostNanos(4001)), Ok(0));

    // Another camera behind the same name is no recovery.
    let recovery = rig.lose();
    let mut other = trial(&session());
    report(&mut other, Camera1).hardware_id = "cam-new".into();
    assert_eq!(rig.tuning.recovered(recovery, &other), None);
    assert!(!rig.can_record());
    // The operator can still unlock and try the settings again.
    let drain = rig.begin_lasting(Request::Unlock);
    assert!(rig.tuning.drained(drain.id));
    assert_eq!(rig.apply(), 1);
}

#[test]
fn a_fault_in_the_middle_keeps_the_phase_and_makes_late_results_worthless() {
    // While recordings are finished, unlocking goes on.
    for drained_first in [true, false] {
        let mut rig = Rig::armed();
        let drain = rig.begin_lasting(Request::Unlock);
        let recovery = rig.lose();
        if drained_first {
            assert!(rig.tuning.drained(drain.id));
            rig.stage(|values| values.frame_rate_hz = 80.0);
            let recovering = RefusalReason::CamerasRecovering;
            assert_eq!(rig.refused(Request::Apply), recovering);
            assert_eq!(rig.refused(Request::Lock), recovering);
        }
        // The operator sees live images again, and only then counts the camera as back.
        let resume = rig.recover(recovery).unwrap();
        assert_eq!(resume.task, CameraTask::Resume);
        assert_eq!(rig.tuning.status().cameras, CameraState::Recovering);
        if !drained_first {
            assert_eq!(rig.tuning.status().phase, Phase::Draining);
            assert!(rig.tuning.drained(drain.id));
        }
        rig.tuning.resumed(resume.id, Ok(()));
        let status = rig.tuning.status();
        assert_eq!(status.phase, Phase::Unlocked);
        assert_eq!(status.cameras, CameraState::Verified);
        assert!(!rig.can_record());
    }

    // In an Apply, whether before or after the cameras confirmed the settings.
    for confirmed in [false, true] {
        let mut rig = rig_with_change();
        let mut action = rig.begin(Request::Apply);
        if confirmed {
            action = rig.configure(action, |_| ()).unwrap();
        }
        let recovery = rig.lose();
        let before = rig.tuning.status();
        assert_eq!(
            before.last_apply.clone().unwrap().result,
            ApplyResult::CamerasLost("a cable".into())
        );
        end_every_way(&mut rig.tuning, &Action::Cameras(action));
        assert_eq!(rig.tuning.status(), before);
        let resume = rig.recover(recovery).unwrap();
        rig.tuning.resumed(resume.id, Ok(()));
        assert_eq!(rig.tuning.status().cameras, CameraState::Verified);
        assert_eq!(rig.apply(), 1);
    }

    // On the way back the operator still sees why the settings were refused.
    for confirmed in [false, true] {
        let mut rig = Rig::unlocked();
        let mut action = fail_an_apply(&mut rig);
        let before = rig.tuning.status();
        if confirmed {
            action = rig.configure(action, |_| ()).unwrap();
        }
        rig.lose();
        let after = rig.tuning.status();
        assert!(matches!(after.last_apply, Some(ref report)
            if matches!(report.result, ApplyResult::Rejected(_))));
        assert_eq!(after.last_apply, before.last_apply);
        assert_eq!(after.operation, before.operation);
        end_every_way(&mut rig.tuning, &Action::Cameras(action));
        assert_eq!(rig.tuning.status(), after);
    }

    // While the history is filled, it has to be filled again.
    let mut rig = Rig::unlocked();
    let first = rig.begin(Request::Lock);
    let recovery = rig.lose();
    let tuning = Err(RejectionReason::Tuning);
    assert_eq!(rig.tuning.may_record(HostNanos(9000)), tuning);
    let second = rig.recover(recovery).unwrap();
    assert_eq!(rig.tuning.may_record(HostNanos(9000)), tuning);
    assert!(!rig.tuning.ready(first.id, HostNanos(7000)));
    assert!(!rig.can_record());
    assert!(rig.tuning.ready(second.id, HostNanos(8000)));
}

#[test]
fn only_the_newest_recovery_counts_and_only_once() {
    let mut rig = Rig::armed();
    let first = rig.lose();
    // The cameras were read back, but fail again before the result arrives.
    let second = rig.lose();
    let before = rig.tuning.status();
    assert_eq!(rig.recover(first), None);
    assert_eq!(rig.tuning.status(), before);
    let restart = rig.recover(second).unwrap();
    let before = rig.tuning.status();
    for old in [first, second] {
        assert_eq!(rig.recover(old), None);
        let failed = Trial::unknown("too late");
        assert_eq!(rig.tuning.recovered(old, &failed), None);
        assert_eq!(rig.tuning.status(), before);
    }
    assert!(rig.tuning.ready(restart.id, HostNanos(2000)));
    let before = rig.tuning.status();
    assert_eq!(rig.recover(second), None);
    assert_eq!(rig.tuning.status(), before);
    assert!(rig.can_record());

    // A recorder that stops does not open its cameras again.
    let recovery = rig.lose();
    rig.tuning.stop();
    assert_eq!(rig.recover(recovery), None);
    assert_eq!(rig.tuning.cameras_lost("a cable"), None);
}

#[test]
fn a_failed_restart_without_tuning_waits_for_the_next_recovery() {
    for at_the_start in [true, false] {
        let (mut rig, mut restart) = Rig::starting();
        if !at_the_start {
            assert!(rig.tuning.ready(restart.id, HostNanos(1000)));
            let recovery = rig.lose();
            restart = rig.recover(recovery).unwrap();
        }
        assert!(rig.tuning.restart_failed(restart.id, "no images".into()));
        let status = rig.tuning.status();
        assert_eq!(status.phase, Phase::Locking);
        assert_eq!(status.cameras, CameraState::Unverified("no images".into()));
        let refused = Err(RejectionReason::NotArmed);
        assert_eq!(rig.tuning.may_record(HostNanos(u64::MAX)), refused);
        end_every_way(&mut rig.tuning, &Action::Cameras(restart));
        assert_eq!(rig.tuning.status(), status);

        // Nobody is there to unlock anything.
        let recovery = rig.lose();
        let restart = rig.recover(recovery).unwrap();
        assert_eq!(restart.task, CameraTask::Restart);
        assert!(rig.tuning.ready(restart.id, HostNanos(3000)));
        assert_eq!(rig.tuning.may_record(HostNanos(3001)), Ok(0));
    }

    // An operator can go on as well.
    let (mut rig, restart) = Rig::starting();
    assert!(rig.tuning.restart_failed(restart.id, "no images".into()));
    rig.take_over(TAB);
    let drain = rig.begin_lasting(Request::Unlock);
    assert!(rig.tuning.drained(drain.id));
    assert_eq!(rig.apply(), 1);
}

#[test]
fn images_that_fail_after_an_unlock_are_noticed() {
    let failed = CameraState::Unverified("no images".into());
    // Before anything else happens, and while recordings are finished.
    for drained_first in [true, false] {
        let mut rig = Rig::unlocked();
        let restart = rig.begin(Request::Lock);
        let drain = rig.begin_lasting(Request::Unlock);
        if drained_first {
            assert!(rig.tuning.drained(drain.id));
        }
        assert!(!rig.tuning.restart_failed(restart.id, "no images".into()));
        assert_eq!(rig.tuning.status().cameras, failed);
        if !drained_first {
            assert!(rig.tuning.drained(drain.id));
        }
        assert_eq!(rig.refused(Request::Lock), RefusalReason::NotVerified);
        assert_eq!(rig.apply(), 1);
    }

    // While the memory for new settings is checked.
    let unlocked_again = || {
        let mut rig = Rig::unlocked();
        let restart = rig.begin(Request::Lock);
        let drain = rig.begin_lasting(Request::Unlock);
        assert!(rig.tuning.drained(drain.id));
        rig.stage(|values| values.frame_rate_hz = 80.0);
        let configure = rig.begin(Request::Apply);
        (rig, restart, configure)
    };
    let not_started = || Err(NotStarted("too little memory".into()));
    let (mut rig, restart, configure) = unlocked_again();
    assert!(!rig.tuning.restart_failed(restart.id, "no images".into()));
    assert_eq!(rig.tuning.status().cameras, CameraState::Changing);
    assert_eq!(rig.tuning.configured(configure.id, not_started()), None);
    assert_eq!(rig.tuning.status().cameras, failed);
    // Or after it.
    let (mut rig, restart, configure) = unlocked_again();
    assert_eq!(rig.tuning.configured(configure.id, not_started()), None);
    assert_eq!(rig.tuning.status().cameras, CameraState::Verified);
    assert!(!rig.tuning.restart_failed(restart.id, "no images".into()));
    assert_eq!(rig.tuning.status().cameras, failed);
    // New settings that were written end the old images.
    let (mut rig, restart, configure) = unlocked_again();
    let commit = rig.configure(configure, |_| ()).unwrap();
    let before = rig.tuning.status();
    assert!(!rig.tuning.restart_failed(restart.id, "no images".into()));
    assert_eq!(rig.tuning.status(), before);
    assert_eq!(rig.tuning.committed(commit.id, Ok(1)), Committed::InEffect);
}

#[test]
fn settings_that_are_half_written_are_never_taken_for_the_old_ones() {
    let mut rig = rig_with_change();
    let configure = rig.begin(Request::Apply);
    let trial = Trial::unknown("the connection broke");
    let restore = rig.tuning.configured(configure.id, Ok(trial)).unwrap();
    assert_restored(&mut rig, restore);
    // On the way back it makes no difference that nothing more was touched.
    let restore = {
        rig.accept(Request::Discard);
        fail_an_apply(&mut rig)
    };
    let not_started = Err(NotStarted("too little memory".into()));
    assert_eq!(rig.tuning.configured(restore.id, not_started), None);
    let unknown = CameraState::Unverified("too little memory".into());
    assert_eq!(rig.tuning.status().cameras, unknown);
}

#[test]
fn a_change_that_a_camera_ignored_is_shown() {
    let mut rig = Rig::unlocked();
    rig.stage(|values| {
        camera(values, Camera1).black_level = 0.03;
        camera(values, Camera2).black_level = 0.1;
    });
    let configure = rig.begin(Request::Apply);
    let commit = rig.configure(configure, |trial| {
        report(trial, Camera1).readback.settings.black_level = 0.0;
        report(trial, Camera2).readback.settings.black_level = 0.125;
    });
    let commit = commit.unwrap();
    assert_eq!(rig.tuning.committed(commit.id, Ok(1)), Committed::InEffect);
    let status = rig.tuning.status();
    let result = status.last_apply.unwrap().result;
    assert_eq!(result, ApplyResult::Applied { revision: 1 });
    let rounded: Vec<String> = status.rounded.iter().map(ToString::to_string).collect();
    assert_eq!(rounded.len(), 2);
    assert!(rounded[0].contains("camera1.black_level") && rounded[0].contains("0.03"));
    assert!(rounded[1].contains("camera2.black_level") && rounded[1].contains("0.125"));
    assert_eq!(status.applied.cameras[&Camera1].black_level, 0.0);
    assert_eq!(status.draft, status.applied);

    // Nothing is listed if the cameras did what was requested.
    rig.stage(|values| values.frame_rate_hz = 80.0);
    rig.stage(|values| camera(values, Camera1).black_level = 1.0);
    rig.apply();
    assert_eq!(rig.tuning.status().rounded, []);
}

#[test]
fn a_rounded_pulse_width_is_named_from_the_start() {
    let requested = session_with_pulse(5.0);
    let on_the_board = |requested: &RequestedSession| {
        let mut trial = trial(requested);
        trial.trigger.as_mut().unwrap().pulse_width_us = 5.0016;
        trial
    };
    let mut rig = Rig::armed();
    let (tuning, restart) =
        Tuning::new(RUN, requested.clone(), &on_the_board(&requested), limits()).unwrap();
    rig.tuning = tuning;
    let rounded = |rig: &Rig| -> Vec<String> {
        let errors = rig.tuning.status().rounded;
        errors.iter().map(ToString::to_string).collect()
    };
    let expected = ["hardware.pulse_width_us was set to 5, but reads back as 5.0016"];
    // It is the only reason why the session file is not up to date.
    assert!(rig.tuning.status().has_unsaved_changes);
    assert_eq!(rounded(&rig), expected);

    // A new revision has the same pulse, together with values that a camera rounded.
    assert!(rig.tuning.ready(restart.id, HostNanos(1000)));
    rig.take_over(TAB);
    let drain = rig.begin_lasting(Request::Unlock);
    assert!(rig.tuning.drained(drain.id));
    rig.stage(|values| camera(values, Camera4).exposure_time_us = 2000.25);
    let configure = rig.begin(Request::Apply);
    let trial = on_the_board(&settings_to_write(&configure));
    let commit = rig.tuning.configured(configure.id, Ok(trial)).unwrap();
    assert_eq!(rig.tuning.committed(commit.id, Ok(1)), Committed::InEffect);
    let exposure = "camera4.exposure_time_us was set to 2000.25, but reads back as 2000.0";
    assert_eq!(rounded(&rig), [exposure, expected[0]]);
}

#[test]
fn a_save_that_the_disk_did_not_confirm_is_shown_until_it_does() {
    let mut rig = Rig::unlocked();
    let not_synced = FileState::NotSynced("the disk failed".into());
    let save = rig.begin_lasting(Request::Save);
    let content = FileContent {
        settings: session(),
        not_synced: Some("the disk failed".into()),
    };
    rig.tuning.file_done(save.id, Ok(content));
    let status = rig.tuning.status();
    assert_eq!(status.file, not_synced);
    assert!(!status.has_unsaved_changes);
    assert_eq!(status.operation.unwrap().state, OperationState::Complete);

    // Neither a failed save nor a reload makes the file safe.
    let save = rig.begin_lasting(Request::Save);
    let failed = FileProblem::AsKnown("disk full".into());
    rig.tuning.file_done(save.id, Err(failed));
    assert_eq!(rig.tuning.status().file, not_synced);
    let reload = rig.begin_lasting(Request::Reload);
    rig.tuning.file_done(reload.id, in_file(session()));
    assert_eq!(rig.tuning.status().file, not_synced);
    // A save asks the disk also if the file has the settings already.
    let save = rig.begin_lasting(Request::Save);
    rig.tuning.file_done(save.id, in_file(session()));
    assert_eq!(rig.tuning.status().file, FileState::Known);
}

#[test]
fn a_save_after_which_the_file_has_other_settings_has_failed() {
    let mut rig = rig_with_change();
    rig.apply();
    let save = rig.begin_lasting(Request::Save);
    // The work ended without a result, and the file was read again.
    let content = FileContent {
        settings: session(),
        not_synced: Some("no result".into()),
    };
    rig.tuning.file_done(save.id, Ok(content));
    let status = rig.tuning.status();
    let reason = "the session file does not have the applied settings".to_owned();
    assert_eq!(
        status.operation.unwrap().state,
        OperationState::Failed(reason)
    );
    assert_eq!(status.file, FileState::NotSynced("no result".into()));
    assert!(status.has_unsaved_changes);
    // The next one works.
    let save = rig.begin_lasting(Request::Save);
    let content = changed(|values| values.frame_rate_hz = 80.0);
    let content = session().with_tuned_values(&content).unwrap();
    rig.tuning.file_done(save.id, in_file(content));
    let status = rig.tuning.status();
    assert_eq!(status.operation.unwrap().state, OperationState::Complete);
    assert!(!status.has_unsaved_changes);
}

/// The file had 100 Hz, and a save of 80 Hz ended like this. Then 100 Hz are applied again.
fn after_a_save_that_ended_with(problem: FileProblem) -> Rig {
    let mut rig = rig_with_change();
    rig.apply();
    let save = rig.begin_lasting(Request::Save);
    rig.tuning.file_done(save.id, Err(problem));
    rig.stage(|values| values.frame_rate_hz = 100.0);
    rig.apply();
    rig
}

#[test]
fn a_file_that_a_save_may_have_replaced_has_to_be_checked() {
    let rig = after_a_save_that_ended_with(FileProblem::AsKnown("disk full".into()));
    let status = rig.tuning.status();
    assert_eq!(status.file, FileState::Known);
    assert!(!status.has_unsaved_changes);

    // The file can have 80 Hz now.
    let uncertain = || FileProblem::Unknown("no answer".into());
    let mut rig = after_a_save_that_ended_with(uncertain());
    let status = rig.tuning.status();
    assert_eq!(status.file, FileState::Unknown("no answer".into()));
    assert!(status.has_unsaved_changes);
    // A reload that fails does not settle it.
    let reload = rig.begin_lasting(Request::Reload);
    let unreadable = FileProblem::Unknown("no access".into());
    rig.tuning.file_done(reload.id, Err(unreadable));
    let status = rig.tuning.status();
    assert_eq!(status.file, FileState::Unknown("no access".into()));
    // One that works does, but only a save asks the disk.
    let reload = rig.begin_lasting(Request::Reload);
    let content = changed(|values| values.frame_rate_hz = 80.0);
    let content = session().with_tuned_values(&content).unwrap();
    rig.tuning.file_done(reload.id, in_file(content));
    let status = rig.tuning.status();
    assert!(matches!(status.file, FileState::NotSynced(_)));
    assert!(status.has_unsaved_changes);
    assert_eq!(status.saved.frame_rate_hz, 80.0);

    // Or a save that works, or that finds the file as it was.
    for (result, state) in [
        (in_file(session()), FileState::Known),
        (
            Err(FileProblem::AsKnown("disk full".into())),
            FileState::NotSynced(String::new()),
        ),
    ] {
        let mut rig = after_a_save_that_ended_with(uncertain());
        let save = rig.begin_lasting(Request::Save);
        rig.tuning.file_done(save.id, result);
        let status = rig.tuning.status();
        assert!(!status.has_unsaved_changes);
        let kind = std::mem::discriminant::<FileState>;
        assert_eq!(kind(&status.file), kind(&state));
    }
}

#[test]
fn a_save_that_hangs_stops_neither_the_operator_nor_recordings_but_other_saves() {
    let mut rig = rig_with_change();
    rig.apply();
    let save = rig.begin_lasting(Request::Save);
    assert_eq!(rig.refused(Request::Lock), RefusalReason::Busy);
    rig.tuning
        .file_overdue(save.id, "no answer for 10 s".into());
    let status = rig.tuning.status();
    let reason = "no answer for 10 s".to_owned();
    assert_eq!(status.file, FileState::Unknown(reason.clone()));
    assert!(status.has_unsaved_changes);
    let failed = OperationState::Failed(reason);
    assert_eq!(status.operation.unwrap().state, failed);
    // Only the first time counts.
    let status = rig.tuning.status();
    rig.tuning.file_overdue(save.id, "still no answer".into());
    assert_eq!(rig.tuning.status(), status);

    for request in [Request::Save, Request::Reload] {
        assert_eq!(rig.refused(request), RefusalReason::Busy);
    }
    rig.stage(|values| values.frame_rate_hz = 90.0);
    assert_eq!(rig.apply(), 2);
    let restart = rig.begin(Request::Lock);
    assert!(rig.tuning.ready(restart.id, HostNanos(9000)));
    assert!(rig.can_record());
    let drain = rig.begin_lasting(Request::Unlock);

    // The end of the save says what the file has, and nothing about the last command.
    let eighty = changed(|values| values.frame_rate_hz = 80.0);
    let eighty = session().with_tuned_values(&eighty).unwrap();
    rig.tuning.file_done(save.id, in_file(eighty));
    let status = rig.tuning.status();
    assert_eq!(status.file, FileState::Known);
    assert_eq!(status.saved.frame_rate_hz, 80.0);
    assert!(status.has_unsaved_changes);
    assert_eq!(status.operation.unwrap().state, OperationState::Running);
    assert!(rig.tuning.drained(drain.id));
    let _ = rig.begin_lasting(Request::Save);
}

#[test]
fn a_late_reload_does_not_replace_a_newer_draft() {
    let mut rig = Rig::unlocked();
    let reload = rig.begin_lasting(Request::Reload);
    rig.tuning.file_overdue(reload.id, "no answer".into());
    rig.stage(|values| values.frame_rate_hz = 90.0);
    let eighty = changed(|values| values.frame_rate_hz = 80.0);
    let eighty = session().with_tuned_values(&eighty).unwrap();
    rig.tuning.file_done(reload.id, in_file(eighty));
    let status = rig.tuning.status();
    assert_eq!(
        (status.draft.frame_rate_hz, status.saved.frame_rate_hz),
        (90.0, 80.0)
    );
    assert_eq!(status.file, FileState::Known);
}

#[test]
fn a_recovery_names_what_is_different() {
    let mut rig = Rig::armed();
    let recovery = rig.lose();
    let mut other = trial(&session());
    other.trigger.as_mut().unwrap().pulse_width_us = 12.0032;
    assert_eq!(rig.tuning.recovered(recovery, &other), None);
    let CameraState::Unverified(reason) = rig.tuning.status().cameras else {
        panic!("verified");
    };
    assert!(
        reason.ends_with("revision 0 again: hardware.pulse_width_us"),
        "{reason}"
    );
}

#[test]
fn a_recorder_starts_only_with_settings_that_a_recovery_accepts() {
    // 213.7 Hz are possible, but not with the margin.
    let values = changed(|values| {
        values.frame_rate_hz = 212.8;
        camera(values, Camera1).readout_region = [0.0, 0.0, 2448.0, 2048.0];
    });
    let requested = session().with_tuned_values(&values).unwrap();
    let start = |trial| Tuning::new(RUN, requested.clone(), &trial, limits());
    let rejected = start(trial(&requested)).unwrap_err();
    assert_eq!(rejected.conflict.errors.len(), 1);
    assert!(start(Trial::unknown("no camera")).is_err());
}

#[test]
fn a_delayed_or_repeated_takeover_changes_nothing() {
    let mut rig = Rig::armed();
    let version = rig.tuning.status().version;
    let take_over = || Command::TakeOver { version };
    let accepted = rig.tuning.command("tab-b", "b-1", take_over());
    let first = accepted.reply.unwrap();
    rig.take_over(TAB);
    let before = rig.tuning.status();
    // Another one that was sent at the same time as the first.
    for command in [take_over(), Command::Claim { version }] {
        let late = rig.tuning.command("tab-b", "b-2", command);
        let reason = late.reply.unwrap_err().reason;
        assert_eq!(reason, RefusalReason::OutdatedVersion);
    }
    // A repeated one gets the old reply as long as that is known.
    let again = |rig: &mut Rig| rig.tuning.command("tab-b", "b-1", take_over()).reply;
    assert_eq!(again(&mut rig).unwrap(), first);
    assert_eq!(rig.tuning.status(), before);
    for _ in 0..126 {
        rig.take_over(TAB);
    }
    assert_eq!(again(&mut rig).unwrap(), first);
    rig.take_over(TAB);
    let before = rig.tuning.status();
    let forgotten = again(&mut rig).unwrap_err().reason;
    assert_eq!(forgotten, RefusalReason::OutdatedVersion);
    assert_eq!(rig.tuning.status(), before);
}

#[test]
fn nothing_from_an_earlier_run_counts() {
    let (mut old, old_restart) = Rig::starting_as(OLD_RUN);
    let (mut rig, restart) = Rig::starting();
    assert!(!rig.tuning.ready(old_restart.id, HostNanos(2000)));
    assert!(!rig.can_record());
    assert!(rig.tuning.ready(restart.id, HostNanos(2000)));

    // The tab stayed open and had control of both, after the same number of changes.
    assert!(old.tuning.ready(old_restart.id, HostNanos(2000)));
    old.take_over(TAB);
    rig.take_over(TAB);
    let before = rig.tuning.status();
    let late = rig
        .tuning
        .command(TAB, "late", old.in_control(Request::Unlock));
    let refusal = late.reply.unwrap_err();
    assert_eq!(refusal.reason, RefusalReason::OtherRun);
    assert_eq!(refusal.version, before.version);
    assert_eq!(late.action, None);
    // The old lease does not even fit to the new version.
    let command = Command::InControl {
        lease: old.lease,
        version: before.version,
        request: Request::Unlock,
    };
    let late = rig.tuning.command(TAB, "late", command);
    assert_eq!(late.reply.unwrap_err().reason, RefusalReason::NotInControl);
    assert_eq!(rig.tuning.status(), before);
}

#[test]
fn a_camera_that_the_session_does_not_have_is_refused() {
    let mut rig = Rig::unlocked();
    let gain = CameraField::Gain;
    for request in [
        Request::EditRegion(Camera3),
        Request::Copy(Camera3, gain),
        Request::Reset(Field::Camera(Camera3, gain)),
    ] {
        assert_eq!(rig.refused(request), RefusalReason::UnknownCamera);
    }
}

#[test]
fn the_noise_of_the_board_is_no_change() {
    let values = changed(|values| values.frame_rate_hz = 59.94);
    let requested = session().with_tuned_values(&values).unwrap();
    let mut trial = trial(&requested);
    trial.trigger.as_mut().unwrap().frame_rate_hz = 59.939_999_999_999_976;
    let (tuning, _) = Tuning::new(RUN, requested.clone(), &trial, limits()).unwrap();
    let status = tuning.status();
    // Such as after a reload, or in the list of rounded values.
    assert!(changes(&requested, &tuning.current().applied).is_empty());
    assert!(!status.has_unsaved_changes && !status.has_unapplied_changes);

    // An exposure of 10000 us fits only into the period of the slower rate.
    let with_rate = |rate| {
        let values = changed(|values| {
            values.frame_rate_hz = rate;
            camera(values, Camera2).exposure_time_us = 10_000.0;
        });
        session().with_tuned_values(&values).unwrap()
    };
    let found = changes(&with_rate(100.0), &with_rate(99.999_999_95));
    assert_eq!(found, [Field::FrameRate].into());
}

fn send_claim(
    rig: &mut Rig,
    tab: &str,
    id: &str,
    command: fn(Version) -> Command,
) -> cam_recorder_tuning::Handled {
    let version = rig.tuning.status().version;
    rig.tuning.command(tab, id, command(version))
}

fn rig_with_change() -> Rig {
    let mut rig = Rig::unlocked();
    rig.stage(|values| values.frame_rate_hz = 80.0);
    rig
}

#[test]
fn a_history_that_never_fills_can_be_given_up() {
    let mut rig = Rig::unlocked();
    let restart = rig.begin(Request::Lock);
    let drain = rig.begin_lasting(Request::Unlock);
    assert!(!rig.tuning.ready(restart.id, HostNanos(7000)));
    assert!(rig.tuning.drained(drain.id));
    assert_eq!(rig.tuning.status().phase, Phase::Unlocked);
    assert_eq!(rig.tuning.status().cameras, CameraState::Verified);
    assert!(!rig.can_record());
}

#[test]
fn a_recorder_that_stops_accepts_nothing_more() {
    let mut rig = Rig::armed();
    let drain = rig.begin_lasting(Request::Unlock);
    rig.tuning.stop();
    assert_eq!(
        rig.tuning.may_record(HostNanos(u64::MAX)),
        Err(RejectionReason::ShuttingDown)
    );
    assert_eq!(
        rig.tuning.status().operation.unwrap().state,
        OperationState::Cancelled
    );
    assert!(!rig.tuning.drained(drain.id));
    assert_eq!(rig.refused(Request::Release), RefusalReason::ShuttingDown);
    let claim = send_claim(&mut rig, "tab-b", "b-1", |version| Command::TakeOver {
        version,
    });
    assert_eq!(claim.reply.unwrap_err().reason, RefusalReason::ShuttingDown);

    // Settings that arrive during the stop are not used, and nothing is restored.
    for trigger in [true, false] {
        let mut rig = rig_with_change();
        let configure = rig.begin(Request::Apply);
        rig.tuning.stop();
        let status = rig.tuning.status();
        assert_eq!(status.phase, Phase::Stopping);
        assert_eq!(status.operation.unwrap().state, OperationState::Cancelled);
        assert_eq!(status.last_apply.unwrap().result, ApplyResult::Cancelled);
        let next = rig.configure(configure, |trial| {
            if !trigger {
                trial.trigger = Err("stopped".into());
            }
        });
        assert_eq!(next, None);
        assert_eq!(rig.tuning.current().number, 0);
        assert!(!rig.can_record());
    }
    // Nor is anything started again after the old settings were written.
    let mut rig = Rig::unlocked();
    let restore = fail_an_apply(&mut rig);
    rig.tuning.stop();
    assert_eq!(rig.configure(restore, |_| ()), None);
    // A recorder that only waits for a trigger shows the stop, too.
    let mut rig = Rig::armed();
    rig.tuning.stop();
    assert_eq!(rig.tuning.status().phase, Phase::Stopping);
    let mut rig = Rig::unlocked();
    let restart = rig.begin(Request::Lock);
    rig.tuning.waiting_for_input(restart.id);
    assert!(rig.tuning.status().waiting_for_input);
    rig.tuning.stop();
    let stopped = rig.tuning.status();
    assert_eq!(stopped.phase, Phase::Stopping);
    assert!(!stopped.waiting_for_input);
    end_every_way(&mut rig.tuning, &Action::Cameras(restart));
    assert_eq!(rig.tuning.status(), stopped);
}

#[test]
fn the_session_file_is_saved_and_read_without_touching_the_cameras() {
    let mut rig = Rig::unlocked();
    assert!(!rig.tuning.status().has_unsaved_changes);
    rig.stage(|values| camera(values, Camera4).gain_db = 2.5);
    rig.apply();
    assert!(rig.tuning.status().has_unsaved_changes);

    let save = rig.begin_lasting(Request::Save);
    let LastingTask::Save(applied) = &save.task else {
        panic!("{save:?}");
    };
    assert_eq!(**applied, rig.tuning.current().applied);
    // A fault of the cameras does not matter for the file.
    let recovery = rig.lose();
    rig.tuning
        .file_done(save.id, Err(FileProblem::AsKnown("disk full".into())));
    let status = rig.tuning.status();
    assert!(status.has_unsaved_changes);
    let failed = OperationState::Failed("disk full".into());
    assert_eq!(status.operation.unwrap().state, failed);
    assert_eq!(status.saved.cameras[&Camera4].gain_db, 0.0);

    let resume = rig.recover(recovery).unwrap();
    rig.tuning.resumed(resume.id, Ok(()));
    let save = rig.begin_lasting(Request::Save);
    let content = session().with_tuned_values(&status.applied).unwrap();
    rig.tuning.file_done(save.id, in_file(content));
    assert!(!rig.tuning.status().has_unsaved_changes);

    let reload = rig.begin_lasting(Request::Reload);
    assert_eq!(reload.task, LastingTask::Reload);
    let edited = changed(|values| values.frame_rate_hz = 70.0);
    let edited = session().with_tuned_values(&edited).unwrap();
    rig.tuning.file_done(reload.id, in_file(edited));
    let status = rig.tuning.status();
    assert_eq!(
        (status.saved.frame_rate_hz, status.draft.frame_rate_hz),
        (70.0, 70.0)
    );
    assert_eq!(status.applied.frame_rate_hz, 100.0);
    assert!(status.has_unapplied_changes);
}

#[test]
fn a_reloaded_draft_is_compared_with_the_cameras_before_an_apply() {
    let mut rig = Rig::unlocked();
    let reload = rig.begin_lasting(Request::Reload);
    let edited = changed(|values| camera(values, Camera1).gain_db = 40.0);
    let edited = session().with_tuned_values(&edited).unwrap();
    rig.tuning.file_done(reload.id, in_file(edited));
    let (reply, action) = rig.send(Request::Apply);
    assert_eq!(reply.unwrap_err().fields[0].field, "camera1.gain_db");
    assert_eq!(action, None);
}

#[test]
fn wrong_values_of_a_reloaded_draft_are_shown_and_corrected_one_by_one() {
    let mut rig = Rig::unlocked();
    let reload = rig.begin_lasting(Request::Reload);
    let edited = changed(|values| {
        camera(values, Camera1).gain_db = 40.0;
        camera(values, Camera2).gain_db = 40.0;
        camera(values, Camera4).readout_region = [8.0, 32.0, 800.0, 602.0];
    });
    let edited = session().with_tuned_values(&edited).unwrap();
    rig.tuning.file_done(reload.id, in_file(edited));
    let invalid = |rig: &Rig| -> Vec<String> {
        let errors = rig.tuning.status().invalid;
        errors.into_iter().map(|error| error.field).collect()
    };
    let roi = ["camera4.roi.x", "camera4.roi.height"];
    assert_eq!(
        invalid(&rig),
        ["camera1.gain_db", "camera2.gain_db", roi[0], roi[1]]
    );
    // Another setting can be changed as well.
    rig.stage(|values| values.frame_rate_hz = 80.0);
    rig.stage(|values| camera(values, Camera2).gain_db = 4.0);
    assert_eq!(invalid(&rig), ["camera1.gain_db", roi[0], roi[1]]);
    // A new wrong value is still refused.
    let mut wrong = rig.tuning.status().draft;
    camera(&mut wrong, Camera1).gain_db = 41.0;
    let (reply, _) = rig.send(Request::Stage(wrong));
    let fields = reply.unwrap_err().fields;
    assert_eq!(fields.len(), 1);
    assert_eq!(fields[0].field, "camera1.gain_db");
    rig.stage(|values| camera(values, Camera4).readout_region = [16.0, 32.0, 800.0, 600.0]);
    assert_eq!(rig.refused(Request::Apply), RefusalReason::InvalidSettings);
    rig.accept(Request::Copy(Camera2, CameraField::Gain));
    assert_eq!(invalid(&rig), [""; 0]);
    rig.apply();
}

#[test]
fn a_draft_can_always_go_back_to_the_values_in_effect() {
    let mut limits = limits();
    limits.cameras.get_mut(&Camera1).unwrap().gain_db = range(0.0, 5.0, None);
    let requested = session();
    let mut rig = Rig::armed();
    let (tuning, restart) =
        Tuning::new(RUN, requested.clone(), &trial(&requested), limits).unwrap();
    rig.tuning = tuning;
    assert!(rig.tuning.ready(restart.id, HostNanos(1000)));
    rig.take_over(TAB);
    let drain = rig.begin_lasting(Request::Unlock);
    assert!(rig.tuning.drained(drain.id));
    // The camera has 6 dB, which is more than it names as its limit.
    rig.stage(|values| camera(values, Camera1).gain_db = 5.0);
    rig.accept(Request::Reset(Field::Camera(Camera1, CameraField::Gain)));
    assert!(!rig.tuning.status().has_unapplied_changes);
}

#[test]
fn editing_a_region_shows_the_whole_sensor_without_changing_the_revision_or_draft() {
    let mut rig = Rig::unlocked();
    rig.stage(|values| values.frame_rate_hz = 80.0);
    rig.apply();
    rig.stage(|values| camera(values, Camera1).gain_db = 10.0);
    let before = rig.tuning.status();
    let revision = rig.tuning.current().clone();
    let configure = rig.begin(Request::EditRegion(Camera2));
    assert_eq!(rig.refused(Request::Lock), RefusalReason::Busy);
    let mut expected = before.applied.clone();
    expected.frame_rate_hz = 30.0;
    camera(&mut expected, Camera2).readout_region = [0.0, 0.0, 2448.0, 2048.0];
    assert_eq!(settings_to_write(&configure).tuned_values(), expected);
    let start = rig.configure(configure, |_| ()).unwrap();
    let CameraTask::Preview {
        camera: Camera2,
        settings,
    } = start.task
    else {
        panic!("{start:?}");
    };
    assert_eq!(settings.tuned_values(), expected);
    assert_eq!(rig.tuning.preview_started(start.id, Ok(())), None);
    let status = rig.tuning.status();
    assert_eq!(status.cameras, CameraState::Previewing(Camera2));
    assert_eq!(status.applied, before.applied);
    assert_eq!(status.draft, before.draft);
    assert_eq!(status.saved, before.saved);
    assert_eq!(status.last_apply, before.last_apply);
    assert_eq!(status.operation.unwrap().state, OperationState::Complete);
    assert!(!rig.can_record());
    rig.accept(Request::Discard);
    for request in [Request::Lock, Request::Apply, Request::EditRegion(Camera1)] {
        assert_eq!(rig.refused(request), RefusalReason::PreviewActive);
    }
    let save = rig.begin_lasting(Request::Save);
    assert_eq!(
        save.task,
        LastingTask::Save(Box::new(revision.applied.clone()))
    );
    rig.tuning
        .file_done(save.id, in_file(revision.requested.clone()));
    rig.stage(|values| camera(values, Camera2).readout_region[0] = 64.0);
    let draft = rig.tuning.status().draft;
    let restore = rig.begin(Request::EndRegionEdit);
    assert_eq!(settings_to_write(&restore), revision.requested);
    let resume = rig.configure(restore, |_| ()).unwrap();
    assert_eq!(resume.task, CameraTask::Resume);
    assert_eq!(rig.refused(Request::Lock), RefusalReason::Busy);
    rig.tuning.resumed(resume.id, Ok(()));
    let after = rig.tuning.status();
    assert_eq!(after.operation.unwrap().state, OperationState::Complete);
    assert_eq!(after.cameras, CameraState::Verified);
    assert_eq!(after.draft, draft);
    assert_eq!(after.last_apply, before.last_apply);
    assert_eq!(*rig.tuning.current(), revision);
    assert_eq!(rig.refused(Request::Lock), RefusalReason::UnappliedChanges);
    rig.accept(Request::Discard);
    let restart = rig.begin(Request::Lock);
    assert!(!rig.can_record());
    assert!(rig.tuning.ready(restart.id, HostNanos(2000)));
}

#[test]
fn a_failed_preview_always_returns_to_the_verified_settings() {
    for fault in 0..3 {
        let mut rig = Rig::unlocked();
        let configure = rig.begin(Request::EditRegion(Camera1));
        let next = rig
            .configure(configure, |trial| match fault {
                0 => {
                    report(trial, Camera1).readback.settings.readout_region =
                        session().settings().cameras[&Camera1]
                            .settings
                            .readout_region
                }
                1 => report(trial, Camera4).speed.link_hz = 2.0,
                _ => (),
            })
            .unwrap();
        let restore = if fault == 2 {
            assert!(matches!(next.task, CameraTask::Preview { .. }));
            rig.tuning
                .preview_started(next.id, Err("no image".into()))
                .unwrap()
        } else {
            next
        };
        assert_eq!(settings_to_write(&restore), session());
        let resume = rig.configure(restore, |_| ()).unwrap();
        rig.tuning.resumed(resume.id, Ok(()));
        let status = rig.tuning.status();
        assert_eq!(status.cameras, CameraState::Verified);
        assert!(matches!(
            status.operation.unwrap().state,
            OperationState::Failed(_)
        ));
        assert_eq!(status.last_apply, None);
        assert_eq!(status.conflict, None);
        assert!(!rig.can_record());
    }
}

#[test]
fn a_refused_end_keeps_the_same_preview_until_the_operator_tries_again() {
    let mut rig = Rig::unlocked();
    let configure = rig.begin(Request::EditRegion(Camera2));
    let start = rig.configure(configure, |_| ()).unwrap();
    assert_eq!(rig.tuning.preview_started(start.id, Ok(())), None);
    rig.stage(|values| camera(values, Camera2).readout_region[0] = 64.0);
    let before = rig.tuning.status();
    let restore = rig.begin(Request::EndRegionEdit);
    let pending = rig.tuning.status();
    assert_eq!(pending.cameras, CameraState::Changing);
    let refused = Err(NotStarted("too little memory".into()));
    assert_eq!(rig.tuning.configured(restore.id, refused), None);
    let after = rig.tuning.status();
    assert_ne!(after.version, pending.version);
    assert_eq!(after.phase, Phase::Unlocked);
    assert_eq!(after.cameras, CameraState::Previewing(Camera2));
    assert_eq!(
        after.operation.unwrap().state,
        OperationState::Failed("too little memory".into())
    );
    assert_eq!(after.draft, before.draft);
    assert_eq!(after.revision, before.revision);
    assert_eq!(after.applied, before.applied);
    assert!(!rig.can_record());
    for request in [Request::Apply, Request::Lock, Request::EditRegion(Camera1)] {
        assert_eq!(rig.refused(request), RefusalReason::PreviewActive);
    }

    let retry = rig.begin(Request::EndRegionEdit);
    assert_eq!(settings_to_write(&retry), session());
    let resume = rig.configure(retry, |_| ()).unwrap();
    assert_eq!(resume.task, CameraTask::Resume);
    rig.tuning.resumed(resume.id, Ok(()));
    assert_eq!(rig.tuning.status().cameras, CameraState::Verified);
    assert_eq!(rig.tuning.status().draft, before.draft);
    assert!(!rig.can_record());
}

#[test]
fn a_refused_rollback_after_a_failed_preview_leaves_the_cameras_unverified() {
    let mut rig = Rig::unlocked();
    let configure = rig.begin(Request::EditRegion(Camera1));
    let start = rig.configure(configure, |_| ()).unwrap();
    let rollback = rig
        .tuning
        .preview_started(start.id, Err("no image".into()))
        .unwrap();
    let refused = Err(NotStarted("cannot restore".into()));
    assert_eq!(rig.tuning.configured(rollback.id, refused), None);
    let status = rig.tuning.status();
    assert_eq!(
        status.cameras,
        CameraState::Unverified("cannot restore".into())
    );
    assert_eq!(
        status.operation.unwrap().state,
        OperationState::Failed("no image".into())
    );
    assert!(!rig.can_record());
    assert_eq!(rig.refused(Request::Lock), RefusalReason::NotVerified);
    assert_eq!(
        rig.refused(Request::EndRegionEdit),
        RefusalReason::NoPreview
    );
}

#[test]
fn a_failed_return_from_preview_keeps_recording_disabled() {
    let mut rig = Rig::unlocked();
    let configure = rig.begin(Request::EditRegion(Camera1));
    let start = rig.configure(configure, |_| ()).unwrap();
    assert_eq!(rig.tuning.preview_started(start.id, Ok(())), None);
    rig.take_over(TAB);
    let restore = rig.begin(Request::EndRegionEdit);
    assert_eq!(
        rig.configure(restore, |trial| trial.trigger = Err("lost".into())),
        None
    );
    assert_eq!(rig.refused(Request::Lock), RefusalReason::NotVerified);
    let status = rig.tuning.status();
    assert!(matches!(
        status.operation.unwrap().state,
        OperationState::Failed(_)
    ));
    assert_eq!(rig.apply(), 1);
}

#[test]
fn a_preview_needs_the_exact_sensor_extent_and_an_unlocked_session() {
    let mut limits = limits();
    limits.cameras.remove(&Camera2);
    limits.cameras.get_mut(&Camera4).unwrap().width.highest -= 1.0;
    let (mut rig, start) = Rig::starting_with(RUN, limits);
    assert!(rig.tuning.ready(start.id, HostNanos(1000)));
    rig.take_over(TAB);
    assert_eq!(
        rig.refused(Request::EditRegion(Camera1)),
        RefusalReason::NotUnlocked
    );
    let drain = rig.begin_lasting(Request::Unlock);
    assert!(rig.tuning.drained(drain.id));
    assert_eq!(
        rig.refused(Request::EndRegionEdit),
        RefusalReason::NoPreview
    );
    assert_eq!(
        rig.refused(Request::EditRegion(Camera2)),
        RefusalReason::UnknownSensorSize
    );
    assert_eq!(
        rig.refused(Request::EditRegion(Camera4)),
        RefusalReason::InvalidSettings
    );
    let configure = rig.begin(Request::EditRegion(Camera1));
    let refused = Err(NotStarted("too little memory".into()));
    assert_eq!(rig.tuning.configured(configure.id, refused), None);
    let status = rig.tuning.status();
    assert_eq!(status.cameras, CameraState::Verified);
    assert!(matches!(
        status.operation.unwrap().state,
        OperationState::Failed(_)
    ));
    assert_eq!(status.last_apply, None);
}

#[test]
fn a_fault_ends_a_preview_and_late_images_do_not_bring_it_back() {
    for running in [false, true] {
        let mut rig = Rig::unlocked();
        rig.stage(|values| values.frame_rate_hz = 10.0);
        rig.apply();
        let before = rig.tuning.status();
        let configure = rig.begin(Request::EditRegion(Camera2));
        assert_eq!(
            settings_to_write(&configure).tuned_values().frame_rate_hz,
            10.0
        );
        let start = rig.configure(configure, |_| ()).unwrap();
        if running {
            assert_eq!(rig.tuning.preview_started(start.id, Ok(())), None);
        }
        let recovery = rig.lose();
        let lost = rig.tuning.status();
        assert_eq!(lost.cameras, CameraState::Recovering);
        assert_eq!(lost.last_apply, before.last_apply);
        assert_eq!(
            rig.refused(Request::EditRegion(Camera2)),
            RefusalReason::CamerasRecovering
        );
        let old = start.id;
        end_every_way(&mut rig.tuning, &Action::Cameras(start));
        assert_eq!(rig.tuning.status(), lost);
        let resume = rig.recover(recovery).unwrap();
        assert_eq!(resume.task, CameraTask::Resume);
        rig.tuning.resumed(resume.id, Ok(()));
        assert_eq!(rig.tuning.status().cameras, CameraState::Verified);
        assert!(!rig.can_record());

        let configure = rig.begin(Request::EditRegion(Camera1));
        let next = rig.configure(configure, |_| ()).unwrap();
        let pending = rig.tuning.status();
        assert_eq!(pending.phase, Phase::ChangingPreview);
        for result in [Ok(()), Err("old image failed".into())] {
            assert_eq!(rig.tuning.preview_started(old, result), None);
            assert_eq!(rig.tuning.status(), pending);
            assert!(!rig.can_record());
        }
        assert_eq!(rig.tuning.preview_started(next.id, Ok(())), None);
        assert_eq!(
            rig.tuning.status().cameras,
            CameraState::Previewing(Camera1)
        );
        assert!(!rig.can_record());
    }
}
