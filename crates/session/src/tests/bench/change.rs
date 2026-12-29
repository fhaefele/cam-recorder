//! The same session, selector, writer and independent log reader across tuning.

use super::*;
use crate::{Disposition, core::TuningStart};
use cam_recorder_camera_protocol::{CameraError, driver_buffers};
use cam_recorder_camera_supervisor::Event as CameraEvent;
use cam_recorder_events::{ConfigurationApplied, TuningRoiContext};

const PREVIEW: RestartPurpose = RestartPurpose::Preview(CameraName::Camera1);

fn closed() -> Closed {
    Closed {
        frame_triggers_stopped: Some(true),
        acknowledgement: AcknowledgementOutput::Low,
    }
}

fn retired(troubles: Vec<Trouble>) -> (Bench, tempfile::TempDir) {
    retiring(RestartPurpose::Apply, troubles)
}

fn retiring(purpose: RestartPurpose, troubles: Vec<Trouble>) -> (Bench, tempfile::TempDir) {
    let (mut bench, root) = captured(
        &Story {
            tuning: vec![(300, Command::Unlock), (350, Command::Replace(purpose))],
            troubles,
            ..Story::default()
        },
        true,
        false,
    );
    bench.core.cameras_closed(closed(), HostNanos(bench.now));
    bench.perform(false);
    assert_eq!(bench.core.disposition, Disposition::Replacing(purpose));
    (bench, root)
}

fn stage(bench: &mut Bench) {
    let Disposition::Replacing(purpose) = bench.core.disposition else {
        panic!("no replacement")
    };
    let apply = purpose == RestartPurpose::Apply;
    let story = Story {
        pre: if apply { 7 } else { 3 },
        ..Story::default()
    };
    let (mut requested, mut readback) = settings(&story, bench.run.path().parent().unwrap());
    if let RestartPurpose::Preview(camera) = purpose {
        let mut values = requested.tuned_values();
        values.cameras.get_mut(&camera).unwrap().readout_region = [0.0, 0.0, 64.0, 32.0];
        requested = requested.with_tuned_values(&values).unwrap();
        let wanted = &requested.settings().cameras[&camera];
        readback
            .cameras
            .get_mut(&wanted.hardware_id)
            .unwrap()
            .settings = wanted.settings.clone();
    }
    let applied = requested.applied(&readback).unwrap();
    let request = OpenRequest::from(requested.settings());
    let layout = request.slot_layout(&readback).unwrap();
    let names = requested
        .settings()
        .cameras
        .keys()
        .copied()
        .collect::<Vec<_>>();
    let mut next = opened(&names, readback);
    let route = &bench.core.plan.route;
    if purpose != RestartPurpose::Restore {
        for (name, shape) in layout.shapes() {
            next.cameras.get_mut(&name).unwrap().driver_buffers = driver_buffers(shape, 200.0);
        }
    }
    let path = if apply {
        bench
            .run
            .save_settings(3, applied.effective_toml())
            .unwrap()
            .path
    } else {
        bench.run.path().join("effective-session.toml")
    };
    let mut events = opening_events(
        &story,
        &requested,
        &applied,
        bench.run.path(),
        &path,
        bench.core.plan.run_id,
    );
    events[0] = EventBody::FrontGpioStartup(route.details.gpio.clone());
    if apply {
        let EventBody::Startup(startup) = &events[1] else {
            unreachable!()
        };
        let change = ConfigurationApplied {
            snapshot: startup.effective_configuration_path.clone(),
            configuration_sha256: startup.configuration_sha256.clone(),
            resolved_configuration: startup.resolved_configuration.clone(),
            requested_configuration: startup.requested_configuration.clone(),
        };
        events.insert(0, EventBody::ConfigurationApplied(change));
    }
    if let RestartPurpose::Preview(camera) = purpose {
        events[1] = EventBody::TuningRoiContext(TuningRoiContext {
            camera_id: next.cameras[&camera].serial.clone(),
            temporary_configuration: serde_json::from_str(applied.canonical_json()).unwrap(),
        });
    }
    let revision = (purpose != RestartPurpose::Restore)
        .then(|| Revision::new(if apply { 3 } else { 0 }, requested, applied).unwrap());
    let pool = ImagePool::allocate(layout, 512u32.try_into().unwrap(), 1 << 30).unwrap();
    let route = route.clone();
    bench.core.opening().unwrap();
    bench
        .core
        .stage_for_tuning(
            TuningStart {
                process: std::process::id(),
                opened: &next,
                request: &request,
                pool: &pool,
                route: &route,
                revision,
                events,
            },
            HostNanos(bench.now),
        )
        .unwrap();
    bench.cameras.replace_for_tuning(pool);
    bench.groups_taken = 0;
    bench.watches_inputs = !story.front;
    bench.window.pre = story.pre;
    bench.core.caught_up(HostNanos(bench.now), true);
    bench.perform(true);
    assert!(!bench.core.images_started());
    assert_eq!(bench.core.plan.revision.number, 0);
    assert!(
        bench
            .events
            .iter()
            .all(|e| !matches!(e.body, EventBody::ConfigurationApplied(_)))
    );
}

fn run(bench: Bench, story: &Story) -> Bench {
    let plan = bench.core.plan.clone();
    bench.capture(story, &plan, &[], false)
}

fn record_after_lock(bench: Bench, root: tempfile::TempDir, revision: u64, rejected: u64) -> Done {
    let directory = bench.run.path().to_owned();
    let bench = run(
        bench,
        &Story {
            requests_ms: vec![550, 1200],
            tuning: vec![(560, Command::ExpectUnlocked), (650, Command::Lock)],
            stop_ms: 1550,
            ..Story::default()
        },
    );
    let done = bench.finish(directory, root);
    assert_eq!(done.outcome.problem, None, "{}", done.log());
    assert_eq!(done.outcome.summary.rejected, rejected);
    assert_eq!(done.outcome.summary.saved_valid, 1);
    let writer = done
        .events
        .iter()
        .find(|e| matches!(e.body, EventBody::WriterComplete(_)))
        .unwrap();
    assert_eq!(writer.configuration_revision, revision);
    assert_eq!(done.count("startup"), 3);
    assert_eq!(done.count("tuning-locked"), 1);
    assert!(
        matches!(
            done.report.outcome(),
            cam_recorder_run_report::Outcome::Complete
                | cam_recorder_run_report::Outcome::Explained
        ),
        "{}",
        done.report.text()
    );
    done
}

pub(super) fn preview() -> (Bench, tempfile::TempDir) {
    let (mut bench, root) = retiring(PREVIEW, vec![]);
    let committed = bench.core.plan.clone();
    stage(&mut bench);
    assert!(!bench.core.previewing());
    let mut bench = run(
        bench,
        &Story {
            requests_ms: vec![430],
            tuning: vec![(480, Command::ControlTurn)],
            ..Story::default()
        },
    );
    assert!(bench.core.previewing());
    assert_eq!(bench.core.plan.opened, committed.opened);
    assert_eq!(bench.core.plan.revision.applied, committed.revision.applied);
    assert!(bench.core.tuning_drained());
    for purpose in [RestartPurpose::Lock, RestartPurpose::Apply, PREVIEW] {
        assert!(
            !bench
                .core
                .retire_for_tuning(purpose, "too early".into(), HostNanos(bench.now))
        );
    }
    let names: Vec<_> = bench
        .events
        .iter()
        .filter(|e| e.acquisition_index.get() == 2)
        .map(|e| e.body.name())
        .collect();
    assert!(
        names.windows(4).any(|events| events
            == [
                "front-gpio-startup",
                "tuning-roi-context",
                "hardware-configuration",
                "acknowledgement-startup",
            ]),
        "{names:?}"
    );
    assert!(names.contains(&"request"));
    assert!(!names.contains(&"acknowledgement"));
    assert!(!names.contains(&"startup"));
    (bench, root)
}

#[test]
fn preview_requires_restore_and_a_separate_lock_with_the_recording_crop() {
    let (mut bench, root) = preview();
    assert!(bench.core.retire_for_tuning(
        RestartPurpose::Restore,
        "return".into(),
        HostNanos(bench.now)
    ));
    bench.perform(true);
    bench = run(bench, &Story::default());
    bench.core.cameras_closed(closed(), HostNanos(bench.now));
    bench.perform(false);
    assert!(bench.core.previewing());
    stage(&mut bench);
    let done = record_after_lock(bench, root, 0, 2);
    assert!(done.events.iter().all(|e| e.configuration_revision == 0));
    assert_eq!(done.count("configuration-applied"), 0);
    assert_eq!(done.accepted[0].acquisition, 4);
    assert_eq!(done.count("tuning-roi-context"), 1);
    let (_, frames) = pulses(done.accepted[0].path.as_ref(), &done.accepted[0]);
    assert!(frames.iter().all(|camera| camera.len() == 9));
}

#[test]
fn preview_loss_requires_the_original_identity_and_a_fresh_recording_pool() {
    let (mut bench, _root) = preview();
    let now = HostNanos(bench.now);
    bench.core.camera_failed("lost preview", true, now);
    bench.core.cameras_closed(closed(), now);
    assert_eq!(bench.core.disposition, Disposition::Recovering);
    bench.core.opening().unwrap();
    let plan = bench.core.plan.clone();
    let request = OpenRequest::from(plan.revision.settings());
    let layout = request.slot_layout(&plan.opened.applied).unwrap();
    let story = Story::default();
    let slots = u32::try_from(story.capacity * (story.pre + story.post) + 400).unwrap();
    let pool = ImagePool::allocate(layout, slots.try_into().unwrap(), 1 << 30).unwrap();
    let restart = |core: &mut Core, opened: &Opened, pool: Option<&ImagePool>| {
        core.restart(
            opened,
            std::process::id(),
            Some(&request),
            &plan.route,
            pool,
            now,
        )
    };
    let mut other = plan.opened.clone();
    other
        .cameras
        .get_mut(&CameraName::Camera1)
        .unwrap()
        .connector += 1;
    assert!(restart(&mut bench.core, &other, Some(&pool)).is_err());
    assert!(restart(&mut bench.core, &plan.opened, None).is_err());
    assert!(restart(&mut bench.core, &plan.opened, Some(&bench.cameras.pool)).is_err());
    assert!(bench.core.previewing());
    restart(&mut bench.core, &plan.opened, Some(&pool)).unwrap();
    assert!(!bench.core.previewing());
    assert_eq!(bench.core.disposition, Disposition::Recovering);
}

#[test]
fn preview_cannot_change_a_window_use_a_different_crop_or_bump_the_revision() {
    let (requested, readback) = settings(&Story::default(), Path::new("/synthetic"));
    let applied = requested.applied(&readback).unwrap();
    let current = Revision::new(0, requested, applied.clone()).unwrap();
    let mut values = applied.tuned_values();
    let camera = CameraName::Camera1;
    let check = |values: &cam_recorder_config::TunedValues, number| {
        let request = applied.with_tuned_values(values).unwrap();
        let wanted = &request.settings().cameras[&camera];
        let mut readback = readback.clone();
        readback.frame_rate_hz = values.frame_rate_hz;
        readback
            .cameras
            .get_mut(&wanted.hardware_id)
            .unwrap()
            .settings = wanted.settings.clone();
        let actual = request.applied(&readback).unwrap();
        Revision::new(number, request, actual)
            .unwrap()
            .check_preview(&current, camera)
    };
    values.frame_rate_hz = 20.0;
    assert!(check(&values, 0).is_err());
    values.cameras.get_mut(&camera).unwrap().readout_region = [0.0, 0.0, 16.0, 4.0];
    assert!(check(&values, 0).is_err());
    values.cameras.get_mut(&camera).unwrap().readout_region = [0.0, 0.0, 64.0, 32.0];
    check(&values, 0).unwrap();
    assert!(check(&values, 1).is_err());
    values.pre_trigger_frames += 1.0;
    assert!(check(&values, 0).is_err());
}

#[test]
fn refused_preview_start_never_publishes_context_or_allows_lock() {
    let (mut bench, root) = retiring(PREVIEW, vec![Trouble::RefuseSecondStart]);
    stage(&mut bench);
    bench = run(bench, &Story::default());
    bench.core.cameras_closed(closed(), HostNanos(bench.now));
    bench.perform(false);
    assert!(!bench.core.previewing());
    assert_eq!(
        bench.core.disposition,
        Disposition::Replacing(RestartPurpose::Restore)
    );
    stage(&mut bench);
    let done = record_after_lock(bench, root, 0, 1);
    assert_eq!(done.count("tuning-roi-context"), 0);
    assert!(done.events.iter().any(
        |e| matches!(&e.body, EventBody::TuningOperationFailed(f) if f.action == "roi-context")
    ));
}

#[test]
fn apply_switches_the_window_and_revision_only_on_a_confirmed_start() {
    let (mut bench, root) = retired(vec![]);
    stage(&mut bench);
    let done = record_after_lock(bench, root, 3, 1);
    let after = done
        .events
        .iter()
        .skip_while(|event| event.acquisition_index.get() == 1);
    let names: Vec<_> = after
        .take(5)
        .map(|event| {
            assert_eq!(event.configuration_revision, 3);
            event.body.name()
        })
        .collect();
    assert_eq!(
        names,
        [
            "configuration-applied",
            "front-gpio-startup",
            "startup",
            "hardware-configuration",
            "acknowledgement-startup"
        ]
    );
    let accepted = &done.accepted[0];
    let (_, frames) = pulses(accepted.path.as_ref(), accepted);
    assert!(frames.iter().all(|camera| camera.len() == 7 + 6));
}

#[test]
fn a_refused_open_or_start_restores_only_the_previous_revision() {
    for started in [false, true] {
        let (mut bench, root) = retired(vec![Trouble::RefuseSecondStart; usize::from(started)]);
        if started {
            stage(&mut bench);
            bench = run(bench, &Story::default());
            assert!(!bench.core.images_started());
            bench.core.cameras_closed(closed(), HostNanos(bench.now));
        } else {
            bench.core.opening().unwrap();
            assert!(
                bench
                    .core
                    .restore_after_refusal("too early".into(), HostNanos(bench.now))
                    .is_err()
            );
            bench.core.opening_closed(closed(), HostNanos(bench.now));
            bench
                .core
                .restore_after_refusal("snapshot failed".into(), HostNanos(bench.now))
                .unwrap();
        }
        bench.perform(false);
        assert_eq!(
            bench.core.disposition,
            Disposition::Replacing(RestartPurpose::Restore)
        );
        stage(&mut bench);
        let done = record_after_lock(bench, root, 0, 1);
        assert_eq!(done.count("configuration-applied"), 0);
        assert_eq!(done.count("tuning-operation-failed"), 1);
        assert_eq!(done.accepted[0].acquisition, if started { 4 } else { 3 });
    }
}

#[test]
fn a_slot_wait_rules_out_restoring_after_a_refused_start() {
    failed_start_after_slot_wait(CameraError::failed("refused restart"));
}

#[test]
fn a_slot_wait_rules_out_retrying_an_unsettled_baseline() {
    failed_start_after_slot_wait(CameraError::UnsettledBaseline);
}

fn failed_start_after_slot_wait(error: CameraError) {
    let (mut bench, root) = retired(vec![]);
    stage(&mut bench);
    let now = HostNanos(bench.now);
    // The helper has an image in hand but cannot send the group yet.
    bench.core.camera(CameraEvent::SlotWait, now);
    bench.perform(true);
    assert!(bench.events.iter().any(|e| matches!(&e.body,
        EventBody::Notice(n) if n.message.contains("free image slot"))));
    bench.core.camera(CameraEvent::Started(Err(error)), now);
    assert_eq!(bench.core.disposition, Disposition::Stopping);
    assert!(bench.core.can_close_cameras());
    let directory = bench.run.path().to_owned();
    let done = bench.finish(directory, root);
    assert!(done.outcome.problem.is_some());
    assert_eq!(done.count("startup"), 1);
    assert_eq!(done.count("configuration-applied"), 0);
    assert_eq!(done.count("tuning-operation-failed"), 1);
}

#[test]
fn the_controller_can_refuse_a_confirmed_camera_start_without_installing_it() {
    let (mut bench, root) = retired(vec![]);
    bench.refuse.store(true, Ordering::Relaxed);
    stage(&mut bench);
    let directory = bench.run.path().to_owned();
    let done = run(bench, &Story::default()).finish(directory, root);
    assert!(done.outcome.problem.is_some());
    assert_eq!(done.count("startup"), 1);
    assert_eq!(done.count("configuration-applied"), 0);
    assert_eq!(done.count("tuning-operation-failed"), 1);
    assert!(
        done.events
            .iter()
            .all(|event| event.configuration_revision == 0)
    );
    assert_eq!(done.usage.retained, 0);
}

#[test]
fn a_stop_flag_during_apply_waits_for_the_queued_stop_reason() {
    let (mut bench, root) = retired(vec![]);
    stage(&mut bench);
    bench.core.cancel_pending_start();
    bench.perform(true);
    let story = Story::default();
    let bench = run(bench, &story);
    assert!(bench.now >= START + story.stop_ms * MS);
    assert_eq!(bench.core.disposition, Disposition::Stopping);
    let directory = bench.run.path().to_owned();
    let done = bench.finish(directory, root);
    assert_eq!(done.outcome.problem, None, "{}", done.log());
    assert_eq!(done.count("configuration-applied"), 0);
    assert_eq!(done.count("tuning-restarting"), 1);
    assert_eq!(done.count("startup"), 1);
    assert_eq!(done.count("tuning-operation-failed"), 1);
}

#[test]
fn a_stop_before_the_first_counter_discards_the_unconfirmed_restart() {
    // The helper sends Counters, Started(Err) and Stopped(Err) in response
    // to Stop. The queued Ctrl+C has already cancelled the tuning command.
    let story = Story {
        troubles: vec![Trouble::SlowSecondStart],
        stop_ms: 500,
        ..Story::default()
    };
    let (mut bench, root) = retired(story.troubles.clone());
    stage(&mut bench);
    let directory = bench.run.path().to_owned();
    let applied = run(bench, &story).finish(directory, root);
    let locked = play(&Story {
        tuning: vec![(300, Command::Unlock), (350, Command::Lock)],
        ..story
    });
    for done in [applied, locked] {
        assert_eq!(done.outcome.problem, None, "{}", done.log());
        assert_eq!(done.starts, 2);
        assert_eq!(done.count("tuning-operation-failed"), 1);
        assert_eq!(done.count("shutdown-requested"), 1);
        assert_eq!(done.count("acquisition-stopped"), 2);
        assert_eq!(done.usage.retained, 0);
        let last = done
            .events
            .iter()
            .filter(|e| e.acquisition_index.get() == 2);
        for event in last {
            assert_eq!(event.configuration_revision, 0);
            match &event.body {
                EventBody::ShutdownRequested(stop) => {
                    assert_eq!(stop.reason, cam_recorder_events::StopReason::CtrlC);
                }
                EventBody::AcquisitionStopped(end) => {
                    assert_eq!(end.frame_triggers_stopped, Some(true));
                    assert!(end.transport_counters.is_none());
                    assert!(end.camera_timing.is_empty());
                }
                EventBody::IntegrityCounters(_)
                | EventBody::CameraTiming(_)
                | EventBody::Startup(_)
                | EventBody::HardwareConfiguration(_)
                | EventBody::ConfigurationApplied(_)
                | EventBody::TuningLocked(_) => panic!("{} before confirmation", event.body.name()),
                _ => {}
            }
        }
        let EventBody::ShutdownComplete(end) = &done.events.last().unwrap().body else {
            panic!("missing shutdown");
        };
        assert_eq!(
            end.stopped.acknowledgement_output,
            AcknowledgementOutput::Low
        );
        assert_eq!(end.stopped.frame_triggers_stopped, Some(true));
        assert_eq!(
            done.report.outcome(),
            cam_recorder_run_report::Outcome::Explained,
            "{}",
            done.report.text()
        );
    }
}
