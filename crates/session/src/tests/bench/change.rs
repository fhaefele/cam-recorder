//! The same session, selector, writer and independent log reader across Apply.

use super::*;
use crate::{Disposition, core::TuningStart};
use cam_recorder_camera_protocol::driver_buffers;
use cam_recorder_events::ConfigurationApplied;

fn closed() -> Closed {
    Closed {
        frame_triggers_stopped: Some(true),
        acknowledgement: AcknowledgementOutput::Low,
    }
}

fn retired(troubles: Vec<Trouble>) -> (Bench, tempfile::TempDir) {
    let (mut bench, root) = captured(
        &Story {
            tuning: vec![(300, Command::Unlock), (350, Command::Apply)],
            troubles,
            ..Story::default()
        },
        true,
        false,
    );
    bench.core.cameras_closed(closed(), HostNanos(bench.now));
    bench.perform(false);
    assert_eq!(
        bench.core.disposition,
        Disposition::Replacing(RestartPurpose::Apply)
    );
    (bench, root)
}

fn stage(bench: &mut Bench, apply: bool) {
    let story = Story {
        pre: if apply { 7 } else { 3 },
        ..Story::default()
    };
    let (requested, readback) = settings(&story, bench.run.path().parent().unwrap());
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
    let path = if apply {
        for (name, shape) in layout.shapes() {
            next.cameras.get_mut(&name).unwrap().driver_buffers = driver_buffers(shape, 200.0);
        }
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
    let revision = apply.then(|| Revision::new(3, requested, applied).unwrap());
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

fn record_after_lock(bench: Bench, root: tempfile::TempDir, revision: u64) -> Done {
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
    assert_eq!(done.outcome.summary.rejected, 1);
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

#[test]
fn apply_switches_the_window_and_revision_only_on_a_confirmed_start() {
    let (mut bench, root) = retired(vec![]);
    stage(&mut bench, true);
    let done = record_after_lock(bench, root, 3);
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
            stage(&mut bench, true);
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
        stage(&mut bench, false);
        let done = record_after_lock(bench, root, 0);
        assert_eq!(done.count("configuration-applied"), 0);
        assert_eq!(done.count("tuning-operation-failed"), 1);
        assert_eq!(done.accepted[0].acquisition, if started { 4 } else { 3 });
    }
}

#[test]
fn the_controller_can_refuse_a_confirmed_camera_start_without_installing_it() {
    let (mut bench, root) = retired(vec![]);
    bench.refuse.store(true, Ordering::Relaxed);
    stage(&mut bench, true);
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
    stage(&mut bench, true);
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
    stage(&mut bench, true);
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
