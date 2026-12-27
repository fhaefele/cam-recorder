//! Who may do what in which phase, and every way out of a phase.

use cam_recorder_events::{HostNanos, RejectionReason};
use cam_recorder_model::CameraName::*;
use cam_recorder_tuning::{
    ApplyResult, CameraField, CameraOutcome, CameraState, Command, Committed, Field,
    OperationState, Phase, RefusalReason, Request, SuggestionKind, Task,
};

use crate::support::*;

#[test]
fn a_change_is_recorded_only_after_it_was_confirmed_and_locked() {
    let mut rig = Rig::armed();
    assert_eq!(rig.tuning.may_record(HostNanos(1001)), Ok(0));

    // Recording is locked out at once, not only after the last recording is finished.
    let drain = rig.begin(Request::Unlock);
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
    assert_eq!(restart.task, Task::Restart);
    assert_eq!(
        rig.tuning.may_record(HostNanos(4000)),
        Err(RejectionReason::Tuning)
    );
    rig.tuning.waiting_for_input(restart.id);
    assert!(rig.tuning.status().waiting_for_input);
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
    let claim = rig.tuning.command("tab-b", "b-1", Command::Claim);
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
    let drain = first.action.unwrap();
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
    let drain = rig.begin(Request::Unlock);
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
    let claim = rig.tuning.command("tab-c", "c-1", Command::Claim);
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
    assert_eq!(rig.begin(Request::Lock).task, Task::Restart);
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
    rig.begin(Request::Unlock);
    for request in edits().into_iter().chain([Request::Unlock]) {
        assert_eq!(rig.refused(request), RefusalReason::Busy);
    }
    let mut rig = Rig::unlocked();
    assert_eq!(rig.refused(Request::Unlock), RefusalReason::AlreadyUnlocked);
    rig.begin(Request::Save);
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
fn assert_restored(rig: &mut Rig, restore: cam_recorder_tuning::Action) {
    assert_eq!(settings_to_write(&restore), rig.tuning.current().requested);
    assert_eq!(rig.tuning.status().cameras, CameraState::Changing);
    assert!(!rig.can_record());
    let resume = rig.configure(restore, |_| ()).unwrap();
    assert_eq!(resume.task, Task::Resume);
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
        trial
            .cameras
            .insert(Camera2, Err("the camera refused Gamma".into()));
        trial.cameras.remove(&Camera4);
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
            CameraOutcome::NotReached,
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
        .configured(configure.id, Err("too little memory".into()));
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
    assert_eq!(rig.begin(Request::Lock).task, Task::Restart);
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
            rig.tuning.restart_failed(restart.id, "no images".into());
        },
        |rig| {
            rig.tuning.cameras_lost("a cable");
            assert_eq!(rig.tuning.recovered(Err("no camera".into())), None);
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

fn fail_an_apply(rig: &mut Rig) -> cam_recorder_tuning::Action {
    rig.stage(|values| values.frame_rate_hz = 80.0);
    let configure = rig.begin(Request::Apply);
    let restore = rig.configure(configure, |trial| trial.trigger = Err("gone".into()));
    restore.unwrap()
}

#[test]
fn a_camera_fault_locks_recording_out_until_the_same_settings_are_back() {
    let mut rig = Rig::armed();
    rig.tuning.cameras_lost("frame 7 is missing");
    assert_eq!(
        rig.tuning.may_record(HostNanos(3000)),
        Err(RejectionReason::NotArmed)
    );
    let restart = rig.tuning.recovered(Ok(trial(&session()))).unwrap();
    assert_eq!(restart.task, Task::Restart);
    assert!(!rig.can_record());
    assert!(rig.tuning.ready(restart.id, HostNanos(4000)));
    assert_eq!(rig.tuning.may_record(HostNanos(4001)), Ok(0));

    // Another camera behind the same name is no recovery.
    rig.tuning.cameras_lost("again");
    let mut other = trial(&session());
    report(&mut other, Camera1).hardware_id = "cam-new".into();
    assert_eq!(rig.tuning.recovered(Ok(other)), None);
    assert!(!rig.can_record());
    // The operator can still unlock and try the settings again.
    let drain = rig.begin(Request::Unlock);
    assert!(rig.tuning.drained(drain.id));
    assert_eq!(rig.apply(), 1);
}

#[test]
fn a_fault_in_the_middle_keeps_the_phase_and_makes_late_results_worthless() {
    // While recordings are finished, unlocking goes on.
    let mut rig = Rig::armed();
    let drain = rig.begin(Request::Unlock);
    rig.tuning.cameras_lost("a cable");
    assert!(rig.tuning.drained(drain.id));
    rig.stage(|values| values.frame_rate_hz = 80.0);
    assert_eq!(
        rig.refused(Request::Apply),
        RefusalReason::CamerasRecovering
    );
    assert_eq!(rig.tuning.recovered(Ok(trial(&session()))), None);

    // In an Apply, whether before or after the cameras confirmed the settings.
    for confirmed in [false, true] {
        let mut rig = rig_with_change();
        let mut action = rig.begin(Request::Apply);
        if confirmed {
            action = rig.configure(action, |_| ()).unwrap();
        }
        rig.tuning.cameras_lost("a cable");
        let before = rig.tuning.status();
        assert_eq!(
            before.last_apply.clone().unwrap().result,
            ApplyResult::CamerasLost("a cable".into())
        );
        end_every_way(&mut rig.tuning, action.id);
        assert_eq!(rig.tuning.status(), before);
        assert_eq!(rig.tuning.recovered(Ok(trial(&session()))), None);
        assert_eq!(rig.tuning.status().cameras, CameraState::Verified);
        assert_eq!(rig.apply(), 1);
    }

    // While the history is filled, it has to be filled again.
    let mut rig = Rig::unlocked();
    let first = rig.begin(Request::Lock);
    rig.tuning.cameras_lost("a cable");
    let second = rig.tuning.recovered(Ok(trial(&session()))).unwrap();
    assert!(!rig.tuning.ready(first.id, HostNanos(7000)));
    assert!(!rig.can_record());
    assert!(rig.tuning.ready(second.id, HostNanos(8000)));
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
    let drain = rig.begin(Request::Unlock);
    assert!(!rig.tuning.ready(restart.id, HostNanos(7000)));
    assert!(rig.tuning.drained(drain.id));
    assert_eq!(rig.tuning.status().phase, Phase::Unlocked);
    assert!(!rig.can_record());
}

#[test]
fn a_recorder_that_stops_accepts_nothing_more() {
    let mut rig = Rig::armed();
    let drain = rig.begin(Request::Unlock);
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
    let claim = rig.tuning.command("tab-b", "b-1", Command::TakeOver);
    assert_eq!(claim.reply.unwrap_err().reason, RefusalReason::ShuttingDown);

    // Settings that arrive during the stop are not used, and nothing is restored.
    for trigger in [true, false] {
        let mut rig = rig_with_change();
        let configure = rig.begin(Request::Apply);
        rig.tuning.stop();
        let next = rig.configure(configure, |trial| {
            if !trigger {
                trial.trigger = Err("stopped".into());
            }
        });
        assert_eq!(next, None);
        assert_eq!(rig.tuning.current().number, 0);
        assert!(!rig.can_record());
    }
    let mut rig = Rig::unlocked();
    let restart = rig.begin(Request::Lock);
    rig.tuning.stop();
    let stopped = rig.tuning.status();
    end_every_way(&mut rig.tuning, restart.id);
    assert_eq!(rig.tuning.status(), stopped);
}

#[test]
fn the_session_file_is_saved_and_read_without_touching_the_cameras() {
    let mut rig = Rig::unlocked();
    assert!(!rig.tuning.status().has_unsaved_changes);
    rig.stage(|values| camera(values, Camera4).gain_db = 2.5);
    rig.apply();
    assert!(rig.tuning.status().has_unsaved_changes);

    let save = rig.begin(Request::Save);
    let Task::Save(applied) = &save.task else {
        panic!("{save:?}");
    };
    assert_eq!(**applied, rig.tuning.current().applied);
    // A fault of the cameras does not matter for the file.
    rig.tuning.cameras_lost("a cable");
    rig.tuning
        .file_done(save.id, Err("changed by another program".into()));
    let status = rig.tuning.status();
    assert!(status.has_unsaved_changes);
    let failed = OperationState::Failed("changed by another program".into());
    assert_eq!(status.operation.unwrap().state, failed);
    assert_eq!(status.saved.cameras[&Camera4].gain_db, 0.0);

    let save = rig.begin(Request::Save);
    let content = session().with_tuned_values(&status.applied).unwrap();
    rig.tuning.file_done(save.id, Ok(content));
    assert!(!rig.tuning.status().has_unsaved_changes);

    let reload = rig.begin(Request::Reload);
    assert_eq!(reload.task, Task::Reload);
    let edited = changed(|values| values.frame_rate_hz = 70.0);
    let edited = session().with_tuned_values(&edited).unwrap();
    rig.tuning.file_done(reload.id, Ok(edited));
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
    let reload = rig.begin(Request::Reload);
    let edited = changed(|values| camera(values, Camera1).gain_db = 40.0);
    let edited = session().with_tuned_values(&edited).unwrap();
    rig.tuning.file_done(reload.id, Ok(edited));
    let (reply, action) = rig.send(Request::Apply);
    assert_eq!(reply.unwrap_err().fields[0].field, "camera1.gain_db");
    assert_eq!(action, None);
}
