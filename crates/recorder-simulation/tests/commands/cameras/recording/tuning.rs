//! Camera tuning through Live while the record command owns the cameras.

mod apply;
mod region;
mod shared;

use super::*;
use crate::chromium::Chromium;
use live::page;
use recovery::events;

fn click(tab: &mut Chromium, selector: &str) {
    tab.wait_for(&format!(
        "document.querySelector('{selector}:enabled')?.getClientRects().length > 0"
    ));
    tab.run(&format!(
        "document.querySelector('{selector}').scrollIntoView({{block: 'center'}})"
    ));
    tab.click(selector);
}

/// One browser tab. Each command is made once, so its name serves as its ID.
struct Operator {
    port: u16,
    lease: Value,
}

impl Operator {
    fn claim(rig: &Rig) -> Self {
        let mut tab = Self {
            port: live::port(rig),
            lease: Value::Null,
        };
        tab.wait("claim", |s| s["phase"] == "Locked");
        tab.lease = tab.send("claim")["lease"].clone();
        assert!(tab.lease.is_object());
        tab.wait("claim", |s| s["controller"] == "operator");
        tab
    }

    fn status(&self, id: &str) -> Value {
        let target = format!("/api/tuning?client=operator&id={id}");
        let answer = page::get(self.port, &target);
        assert_eq!(
            answer.status,
            200,
            "{}",
            String::from_utf8_lossy(&answer.body)
        );
        answer.json()
    }

    fn send(&self, command: &str) -> Value {
        self.post(command, json!(command))
    }

    fn post(&self, command: &str, request: Value) -> Value {
        let body = json!({
            "client": "operator", "id": command, "request": request,
            "version": self.status(command)["version"], "lease": self.lease
        })
        .to_string();
        let headers = format!(
            "Host: localhost:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
            self.port,
            body.len()
        );
        let mut socket = page::send(self.port, "POST", "/api/tuning", &headers);
        socket.write_all(body.as_bytes()).unwrap();
        let answer = page::read(socket);
        assert_eq!(
            answer.status,
            200,
            "{}",
            String::from_utf8_lossy(&answer.body)
        );
        let receipt = answer.json();
        assert_eq!(receipt["accepted"], true, "{command} {receipt}");
        receipt
    }

    fn wait(&self, id: &str, ready: impl Fn(&Value) -> bool) -> Value {
        let started = Instant::now();
        loop {
            let status = self.status(id);
            if ready(&status) {
                return status;
            }
            assert!(started.elapsed() < page::PATIENCE, "{id} {status}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn completed(&self, command: &str) -> Value {
        let status = self.wait(command, |s| {
            let state = &s["outcome"]["state"];
            !state.is_null() && state != "running"
        });
        assert_eq!(status["outcome"]["state"], "complete", "{status}");
        status
    }

    fn reload_edit(&self, rig: &Rig) {
        rig.session
            .change("pre_trigger_frames = 4", "pre_trigger_frames = 5 # history");
        self.send("reload");
        let edited = self.completed("reload");
        assert_eq!(edited["draft"]["pre_trigger_frames"], 5.0);
        assert_eq!(edited["applied"]["pre_trigger_frames"], 4.0);
        assert_eq!(edited["has_unapplied_changes"], true);
    }
}

fn try_while_disabled(rig: &Rig, screen: &mut File, count: usize) {
    press(screen);
    wait_for_all(&rig.session, "request", count);
    assert_eq!(rig.board().calls(Step::RaiseAcknowledgement), 0);
}

#[test]
fn ignored_hangup_does_not_interrupt_reloading_settings_or_resuming_capture() {
    let rig = live::configured("port = 0");
    let (screen, _terminal, mut recorder, _) = rig.armed_with_signals(None, "HUP");
    let tab = Operator::claim(&rig);
    tab.send("unlock");
    assert_eq!(tab.completed("unlock")["phase"], "Unlocked");
    drop(screen);
    rig.wait_for_message("Keyboard input ended", recorder.child());
    tab.reload_edit(&rig);
    tab.send("discard");
    assert_eq!(tab.completed("discard")["has_unapplied_changes"], false);
    tab.send("lock");
    tab.wait("lock", |s| s["phase"] == "Locked");
    signal(recorder.child(), Signal::TERM);
    rig.finish(recorder.into_child(), 0);
    let log = rig.log();
    assert_eq!(one(&log, "shutdown-requested")["reason"], "sigterm");
    assert_eq!(rig.board().calls(Step::StartTriggers), 2);
    assert_eq!(rig.board().calls(Step::RaiseAcknowledgement), 0);
}

#[test]
fn unlock_drains_the_recording_and_lock_requires_fresh_history() {
    let mut rig = live::configured("port = 0");
    // Leave a second to unlock during post capture, and hold the next
    // startup long enough to make a request while Lock is in progress.
    rig.session
        .change("frame_rate_hz = 125", "frame_rate_hz = 32");
    rig.script.faults.push(
        PlannedFault::new(Step::StartTriggers, Fault::Slow(Duration::from_millis(500))).after(1),
    );
    let (mut screen, _terminal, child, _) = rig.armed_keyboard(Some("wait for release"));
    let tab = Operator::claim(&rig);
    press(&mut screen);
    wait_for(&rig.session, "request");
    tab.send("unlock");
    wait_for(&rig.session, "writer-start");
    let draining = tab.wait("unlock", |s| s["phase"] == "Draining");
    assert_eq!(draining["outcome"]["state"], "running");
    press(&mut screen);
    wait_for_all(&rig.session, "request", 2);
    fs::write(rig.session.directory.path().join("waiting"), "").unwrap();
    assert_eq!(tab.completed("unlock")["phase"], "Unlocked");
    press(&mut screen);
    wait_for_all(&rig.session, "request", 3);

    tab.reload_edit(&rig);
    tab.send("discard");
    assert_eq!(tab.completed("discard")["has_unapplied_changes"], false);
    tab.send("save");
    let saved = tab.completed("save");
    assert_eq!(saved["saved"], saved["applied"]);
    let file = cam_recorder_config::load(rig.session.config.as_ref()).unwrap();
    assert_eq!(file.session.tuned_values().pre_trigger_frames, 4.0);
    assert!(
        String::from_utf8(file.source)
            .unwrap()
            .contains("# history")
    );

    tab.send("lock");
    tab.wait("lock", |s| s["phase"] == "Locking");
    press(&mut screen);
    wait_for_all(&rig.session, "request", 4);
    assert_eq!(rig.board().calls(Step::RaiseAcknowledgement), 1);
    let locked = tab.wait("lock", |s| s["phase"] == "Locked");
    assert_eq!(locked["revision"], 0);
    let mut page = live::watch(&rig);
    live::until(&mut page, "armed");
    press(&mut screen);
    wait_for_all(&rig.session, "capacity-released", 2);
    signal(&child, Signal::INT);
    let last = rig.finish(child, 0);
    assert_eq!(last["summary"]["saved_valid"], 2);
    assert_eq!(last["summary"]["rejected"], 3);
    let board = rig.board();
    assert_eq!(board.calls(Step::Open), 1);
    assert_eq!(board.calls(Step::StartTriggers), 2);
    assert_eq!(board.calls(Step::RaiseAcknowledgement), 2);

    let log = rig.log();
    let mut sequence = log.iter();
    assert!(sequence.any(|e| e["event"] == "lifecycle" && e["state"] == "tuning-draining"));
    for name in [
        "capture-complete",
        "writer-complete",
        "capacity-released",
        "publication-drained",
        "tuning-unlocked",
        "tuning-reload",
        "tuning-overwrite",
        "acquisition-stopped",
        "tuning-restarting",
        "startup",
        "tuning-locked",
        "trigger-eligibility",
        "request",
        "writer-complete",
    ] {
        assert!(
            sequence.any(|e| e["event"] == name),
            "missing or out of order {name}"
        );
    }
    assert_eq!(one(&log, "tuning-locked")["pre_trigger_frames"], 4);
    let requests = events(&log, "request");
    let decisions: Vec<_> = requests.iter().map(|r| &r["decision"]).collect();
    assert_eq!(
        decisions,
        ["accepted", "tuning", "tuning", "tuning", "accepted"]
    );
    assert_eq!(requests[0]["capture_acquisition_index"], 1);
    assert_eq!(requests[4]["capture_acquisition_index"], 2);
    let acknowledged: Vec<_> = events(&log, "acknowledgement")
        .into_iter()
        .filter(|e| e["phase"] == "command-issued")
        .map(|e| &e["event_id"])
        .collect();
    assert_eq!(
        acknowledged,
        [&requests[0]["event_id"], &requests[4]["event_id"]]
    );
    check_images(requests[0]["event_id"].as_str().unwrap());
    // DMA frame IDs restart at one. Pixels still carry the pulse number
    // since this board was opened, including the time spent tuning.
    let before = &one(&log, "acquisition-stopped")["frame_ids"];
    let pulses = before["synthetic-1"].as_u64().unwrap();
    assert_eq!(before["synthetic-2"], pulses);
    check_window_after(requests[4]["event_id"].as_str().unwrap(), pulses, None);
    assert_eq!(rig.inspect()["outcome"], "complete");
}

#[test]
fn recovery_keeps_the_operator_draft_and_recording_disabled() {
    let mut rig = recovery::live_with_fault(300);
    rig.reopen(Script {
        pace: Pace::RealTime,
        ..Script::default()
    });
    let (mut screen, _terminal, child, _) = rig.armed_keyboard(None);
    let tab = Operator::claim(&rig);
    tab.send("unlock");
    assert_eq!(tab.completed("unlock")["phase"], "Unlocked");
    tab.reload_edit(&rig);
    wait_for(&rig.session, "recovery-complete");
    let status = tab.wait("reload", |s| s["cameras"]["state"] == "Verified");
    assert_eq!(status["phase"], "Unlocked");
    assert_eq!(status["controller"], "operator");
    assert_eq!(status["draft"]["pre_trigger_frames"], 5.0);
    assert_eq!(status["applied"]["pre_trigger_frames"], 4.0);
    press(&mut screen);
    wait_for(&rig.session, "request");
    signal(&child, Signal::INT);
    let last = rig.finish(child, 0);
    assert_eq!(last["summary"]["accepted"], 0);
    assert_eq!(rig.board().calls(Step::RaiseAcknowledgement), 0);
    let log = rig.log();
    recovery::check_run(&log);
    let completed = one(&log, "recovery-complete");
    assert_eq!(completed["trigger_gate_open"], false);
    assert_eq!(completed["trigger_eligible"], false);
    assert!(events(&log, "tuning-locked").is_empty());
    assert_eq!(one(&log, "request")["decision"], "tuning");
    assert_eq!(rig.inspect()["outcome"], "explained");
}
