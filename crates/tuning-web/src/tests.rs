use std::{fs, path::PathBuf, thread};

use cam_recorder_tuning::{CameraAction, CameraTask, Committed, FileProblem, NotStarted};
use proptest::prelude::*;
use serde_json::{Value, json};

use super::*;

#[path = "../../tuning/tests/tuning/support.rs"]
#[allow(dead_code, reason = "shared camera simulation")]
pub(super) mod support;

#[test]
fn settings_identify_the_opened_file_without_revealing_the_link_target() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("source.toml");
    let link = directory.path().join("session.toml");
    fs::write(&path, support::SESSION).unwrap();
    std::os::unix::fs::symlink(&path, &link).unwrap();
    let file = cam_recorder_config::load(&link).unwrap();
    let (routes, _owner) = connect(&support::Rig::unlocked().tuning, file).unwrap();
    let request = request(Method::Get, "/api/tuning", vec![]);
    let body = routes.answer(&request).unwrap().body();
    let status: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(status["session_file"], link.to_str().unwrap());
    assert!(!status.to_string().contains("source.toml"));
}

struct Recorder {
    _directory: tempfile::TempDir,
    path: PathBuf,
    routes: Routes,
    owner: Owner,
    tuning: Tuning,
    action: Option<Action>,
    events: Vec<FileEvent>,
    now: Instant,
}

fn request(method: Method, path: &str, body: Vec<u8>) -> Request {
    Request {
        method,
        path: path.into(),
        query: Default::default(),
        body,
    }
}

impl Recorder {
    fn new() -> Self {
        Self::with_tuning(support::Rig::unlocked().tuning)
    }

    fn with_tuning(tuning: Tuning) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.toml");
        fs::write(&path, support::SESSION).unwrap();
        let file = cam_recorder_config::load(&path).unwrap();
        let (routes, owner) = connect(&tuning, file).unwrap();
        Self {
            _directory: directory,
            path,
            routes,
            owner,
            tuning,
            action: None,
            events: Vec::new(),
            now: Instant::now(),
        }
    }

    fn status(&self, id: &str) -> Value {
        let mut get = request(Method::Get, "/api/tuning", vec![]);
        get.query = [("client", support::TAB), ("id", id)].into_iter().collect();
        serde_json::from_slice(&self.routes.answer(&get).unwrap().body()).unwrap()
    }

    fn command(&self, id: &str, edit: Value) -> Value {
        json!({"client":support::TAB,"id":id,"version":self.status("")["version"],
        "lease":{"run":support::RUN.to_string(),"number":"1"},"request":edit})
    }

    fn queue(&self, body: &Value) -> Receiver<Receipt> {
        let order = protocol::parse(body.to_string().as_bytes()).unwrap();
        let (tx, rx) = mpsc::sync_channel(1);
        self.routes.sender.try_send(Message(order, tx)).unwrap();
        rx
    }

    fn turn(&mut self) {
        match self.owner.service(&mut self.tuning, self.now) {
            Some(Service::File(event)) => self.events.push(event),
            Some(Service::Action(action)) => assert!(
                self.action.replace(action).is_none(),
                "repeated hardware action"
            ),
            None => (),
        }
    }

    fn send(&mut self, body: &Value) -> Value {
        let result = self.queue(body);
        self.turn();
        protocol::receipt(result.try_recv().unwrap())
    }

    fn accept(&mut self, id: &str, edit: Value) {
        let reply = self.send(&self.command(id, edit));
        assert_eq!(reply["accepted"], true, "{reply}");
    }

    fn answer(&mut self, request: Request) -> Response {
        let routes = self.routes.clone();
        let client = thread::spawn(move || routes.answer(&request).unwrap());
        while !client.is_finished() {
            self.turn();
            thread::yield_now();
        }
        client.join().unwrap()
    }

    fn file(&mut self, id: &str, edit: &str) -> Value {
        self.accept(id, json!(edit));
        let end = Instant::now() + Duration::from_secs(20);
        while self.owner.file_pending() {
            assert!(Instant::now() < end);
            thread::yield_now();
            self.turn();
        }
        self.status(id)
    }

    fn configure(&mut self, refusal: Option<&str>) -> Option<CameraAction> {
        let Some(Action::Cameras(action)) = self.action.take() else {
            panic!()
        };
        let CameraTask::Configure(values) = action.task else {
            panic!()
        };
        let result = match refusal {
            Some(reason) => Err(NotStarted(reason.into())),
            None => Ok(support::trial(&values)),
        };
        self.tuning.configured(action.id, result)
    }

    fn finish_apply(&mut self, refusal: Option<&str>) {
        if let Some(commit) = self.configure(refusal) {
            assert!(matches!(commit.task, CameraTask::Commit(_)));
            assert_eq!(self.tuning.committed(commit.id, Ok(7)), Committed::InEffect);
        }
        self.turn();
    }
}

#[test]
fn early_settings_requests_can_retry_until_tuning_starts_or_fails() {
    let recorder = Recorder::new();
    for connected in [Some(recorder.routes.clone()), None] {
        let routes = OnceLock::new();
        let status = |method, path| {
            Routes::answer_during_startup(&routes, &request(method, path, vec![]))
                .map(|response| response.status())
        };
        // A missing handler is a permanent 404 in Live. Only startup is temporary.
        let paths = ["/api/tuning", "/api/tuning/tuned-session.toml"];
        for path in paths {
            assert_eq!(status(Method::Get, path), Some(503));
        }
        assert_eq!(status(Method::Post, "/api/tuning"), Some(503));
        assert_eq!(status(Method::Get, "/api/tuning/other"), None);

        let expected = connected.as_ref().map(|_| 200);
        assert!(routes.set(connected).is_ok());
        for path in paths {
            assert_eq!(status(Method::Get, path), expected);
        }
        assert_eq!(status(Method::Get, "/api/tuning/other"), None);
    }
}

#[test]
fn a_retry_after_takeover_finds_both_the_receipt_and_the_result() {
    let mut r = Recorder::new();
    let mut draft = r.status("")["draft"].take();
    let exposure = 4000.4999999999995;
    draft["cameras"]["camera1"]["exposure_time_us"] = json!(exposure);
    r.accept("edit", json!({"stage":draft}));
    assert_eq!(r.status("")["draft"], draft);
    let apply = r.command("apply", json!("apply"));
    drop(r.queue(&apply));
    r.turn();
    let first = r.send(&apply);
    assert_eq!(first["accepted"], true);
    assert_eq!(r.status("apply")["outcome"]["state"], "running");
    let takeover =
        json!({"client":"b","id":"claim","version":first["version"],"request":"take-over"});
    let lease = r.send(&takeover)["lease"].take();
    r.finish_apply(None);
    let status = r.status("apply");
    assert_eq!(status["revision"], 7);
    assert_eq!(status["limits"]["max_window_frames"], 100_000);
    assert_eq!(
        status["applied"]["cameras"]["camera1"]["exposure_time_us"],
        4000.0
    );
    assert_eq!(status["rounded"][0]["field"], "camera1.exposure_time_us");
    assert_eq!(
        r.send(&r.command("lost", json!("discard")))["reason"],
        "NotInControl"
    );
    let discard = json!({"client":"b","id":"edit","version":status["version"],"lease":lease,"request":"discard"});
    assert_eq!(r.send(&discard)["accepted"], true);
    assert_eq!(r.status("apply")["outcome"]["state"], "complete");
    assert_eq!(r.send(&apply), first);
    assert_eq!(
        r.send(&r.command("apply", json!("lock")))["reason"],
        "ReusedOperation"
    );
    assert!(r.action.is_none());
}

#[test]
fn region_preview_identifies_the_camera_only_while_the_full_sensor_is_live() {
    let mut r = Recorder::new();
    let before = r.status("");
    r.accept("start", json!({"edit-region": "camera2"}));
    let starting = r.status("start");
    assert_eq!(starting["phase"], "ChangingPreview");
    assert_eq!(starting["cameras"], json!({"state": "Changing"}));
    assert_eq!(starting["outcome"]["state"], "running");
    let start = r.configure(None).unwrap();
    assert!(matches!(start.task, CameraTask::Preview { .. }));
    r.turn();
    assert_eq!(r.status("start")["cameras"]["state"], "Changing");
    assert!(r.tuning.preview_started(start.id, Ok(())).is_none());
    r.turn();
    let live = r.status("start");
    assert_eq!(live["phase"], "Unlocked");
    assert_eq!(
        live["cameras"],
        json!({"state": "Previewing", "camera": "camera2"})
    );
    assert_eq!(live["outcome"]["state"], "complete");
    assert_eq!(live["applied"], before["applied"]);

    let mut draft = live["draft"].clone();
    draft["cameras"]["camera2"]["roi"][0] = json!(64.0);
    r.accept("move", json!({"stage": draft}));
    r.accept("end", json!("end-region-edit"));
    let ending = r.status("end");
    assert_eq!(ending["phase"], "ChangingPreview");
    assert_eq!(ending["cameras"], json!({"state": "Changing"}));
    let resume = r.configure(None).unwrap();
    assert_eq!(resume.task, CameraTask::Resume);
    r.tuning.resumed(resume.id, Ok(()));
    r.turn();
    let after = r.status("end");
    assert_eq!(after["outcome"]["state"], "complete");
    assert_eq!(after["cameras"], json!({"state": "Verified"}));
    assert_eq!(after["revision"], before["revision"]);
    assert_eq!(after["draft"], draft);
}

#[test]
fn region_commands_require_the_current_lease_and_a_camera_in_the_session() {
    let mut r = Recorder::new();
    let start = json!({"edit-region": "camera1"});
    let end = json!("end-region-edit");
    let absent = r.command("absent", json!({"edit-region": "camera3"}));
    assert_eq!(r.send(&absent)["reason"], "UnknownCamera");
    assert_eq!(
        r.send(&r.command("early", end.clone()))["reason"],
        "NoPreview"
    );

    let renew = json!({
        "client": support::TAB, "id": "renew", "version": r.status("")["version"], "request": "claim"
    });
    assert_eq!(r.send(&renew)["accepted"], true);
    for (id, edit) in [("start", start), ("end", end)] {
        let stale = r.command(id, edit);
        assert_eq!(r.send(&stale)["reason"], "NotInControl");
        let mut missing = stale;
        missing.as_object_mut().unwrap().remove("lease");
        let post = request(
            Method::Post,
            "/api/tuning",
            missing.to_string().into_bytes(),
        );
        assert_eq!(r.routes.answer(&post).unwrap().status(), 400);
    }
    assert!(r.action.is_none());
}

#[test]
fn an_invalid_draft_or_conflict_never_reaches_a_camera() {
    let mut r = Recorder::new();
    let mut draft = r.status("")["draft"].take();
    draft["cameras"]["camera1"]["gain_db"] = json!(25);
    let body = r.command("bad", json!({"stage":draft})).to_string();
    let reply = r.answer(request(Method::Post, "/api/tuning", body.into_bytes()));
    let reply: Value = serde_json::from_slice(&reply.body()).unwrap();
    assert_eq!(
        r.status("")["limits"]["cameras"]["camera1"]["gain_db"]["highest"],
        24.0
    );
    assert_eq!(reply["reason"], "InvalidSettings");
    assert_eq!(
        reply["fields"][0]["message"],
        "camera1.gain_db must be from 0 to 24 (got 25)"
    );
    draft["cameras"]["camera1"]["gain_db"] = json!(3);
    draft["frame_rate_hz"] = json!(500);
    r.accept("edit", json!({"stage":draft}));
    assert_eq!(
        r.send(&r.command("early", json!("lock")))["reason"],
        "UnappliedChanges"
    );
    assert_eq!(
        r.send(&r.command("too-fast", json!("apply")))["reason"],
        "InvalidSettings"
    );
    assert!(r.action.is_none());
    assert!(r.status("")["conflict"]["suggestions"][0]["lower-rate"].is_number());
    r.accept("fix", json!({"use-suggestion":"lower-rate"}));
    r.accept("apply", json!("apply"));
    r.finish_apply(Some("no memory"));
    assert_eq!(r.status("apply")["outcome"]["state"], "failed");
    r.accept("retry", json!("apply"));
    r.tuning.cameras_lost("cable").unwrap();
    drop(r.action.take());
    r.turn();
    let status = r.status("retry");
    assert_eq!(status["cameras"]["state"], "Recovering");
    assert_eq!(status["outcome"]["state"], "failed");
    assert_eq!(status["revision"], 0);
}

#[test]
fn a_save_requires_reload_after_an_external_edit_and_preserves_comments() {
    let mut r = Recorder::new();
    let changed = support::SESSION.replace("100", "80") + "# lamp\n";
    fs::write(&r.path, &changed).unwrap();
    let status = r.file("first", "save");
    assert_eq!(status["file"]["state"], "Unknown");
    assert_eq!(fs::read_to_string(&r.path).unwrap(), changed);
    let status = r.file("read", "reload");
    assert_eq!(status["draft"]["frame_rate_hz"], 80.0);
    assert_eq!(status["applied"]["frame_rate_hz"], 100.0);
    let export = r.answer(request(
        Method::Get,
        "/api/tuning/tuned-session.toml",
        vec![],
    ));
    assert_eq!(
        export.body(),
        r.tuning.current().applied.effective_toml().as_bytes()
    );
    r.accept("keep", json!("discard"));
    assert_eq!(r.file("write", "save")["outcome"]["state"], "complete");
    assert!(fs::read_to_string(&r.path).unwrap().contains("# lamp"));
    assert_eq!(r.file("again", "save")["file"]["state"], "Known");
    assert!(matches!(
        r.events.as_slice(),
        [
            FileEvent {
                outcome: FileOutcome::Failed(FileProblem::Unknown(_)),
                ..
            },
            FileEvent {
                outcome: FileOutcome::Reloaded,
                ..
            },
            FileEvent {
                outcome: FileOutcome::Overwritten { not_synced: None },
                ..
            },
            FileEvent {
                outcome: FileOutcome::Unchanged { not_synced: None },
                ..
            },
        ]
    ));
}

#[test]
fn a_file_answer_precedes_the_next_command_and_retry_does_not_repeat_it() {
    let mut r = Recorder::new();
    let (files, work, done) = files::Files::channels();
    r.owner.files = files;
    let request = r.command("save-once", json!("save"));
    let accepted = r.send(&request);
    assert!(matches!(work.try_recv(), Ok(Work::Save(_))));
    let retry = r.queue(&request);
    done.send(Err(FileProblem::AsKnown("disk full".into())))
        .unwrap();
    r.turn();
    assert!(matches!(retry.try_recv(), Err(mpsc::TryRecvError::Empty)));
    assert_eq!(r.status("save-once")["outcome"]["state"], "failed");
    r.turn();
    assert_eq!(protocol::receipt(retry.try_recv().unwrap()), accepted);
    assert!(work.try_recv().is_err());
    assert_eq!(
        r.events,
        [FileEvent {
            operation: "save-once".into(),
            action: "save",
            revision: 0,
            late: false,
            outcome: FileOutcome::Failed(FileProblem::AsKnown("disk full".into())),
        }]
    );
}

#[test]
fn export_tracks_the_applied_revision_while_a_save_is_stuck() {
    let mut r = Recorder::new();
    let (files, work, done) = files::Files::channels();
    r.owner.files = files;
    let get = request(Method::Get, "/api/tuning/tuned-session.toml", vec![]);
    let old = r.routes.answer(&get).unwrap();
    let initial = r.owner.latest.export.clone();
    r.accept("write", json!("save"));
    assert!(matches!(work.try_recv(), Ok(Work::Save(_))));
    r.now += Duration::from_secs(5);
    r.turn();

    let mut draft = r.status("")["draft"].take();
    draft["frame_rate_hz"] = json!(80);
    r.accept("edit", json!({"stage":draft}));
    assert!(Arc::ptr_eq(&initial, &r.owner.latest.export));
    r.accept("apply", json!("apply"));
    r.finish_apply(None);
    assert_eq!(r.status("")["revision"], 7);
    for command in ["save", "reload"] {
        assert_eq!(
            r.send(&r.command(command, json!(command)))["reason"],
            "Busy"
        );
    }
    assert!(r.owner.file_pending());

    // Downloads need neither a turn of the recorder nor a file worker reply.
    let content = r.owner.latest.export.clone();
    let readers = Arc::strong_count(&content);
    let first = r.routes.answer(&get).unwrap();
    let second = r.routes.answer(&get).unwrap();
    assert_eq!(Arc::strong_count(&content), readers + 2);
    assert_eq!(first.status(), 200);
    assert_eq!(
        first.body(),
        r.tuning.current().applied.effective_toml().as_bytes()
    );
    assert_eq!(second.body(), first.body());
    assert_ne!(old.body(), first.body());
    assert_eq!(old.body(), initial.as_bytes());
    done.send(Ok((
        support::session(),
        FileOutcome::Overwritten {
            not_synced: Some("sync failed".into()),
        },
    )))
    .unwrap();
    r.turn();
    assert!(!r.owner.file_pending());
    assert_eq!(r.status("apply")["outcome"]["state"], "complete");
    assert_eq!(r.status("write")["outcome"]["state"], "failed");
    assert!(matches!(r.events[0].outcome, FileOutcome::Overdue(_)));
    assert_eq!(
        r.events[1..],
        [FileEvent {
            operation: "write".into(),
            action: "save",
            revision: 0,
            late: true,
            outcome: FileOutcome::Overwritten {
                not_synced: Some("sync failed".into())
            },
        }]
    );
}

#[test]
fn live_edits_require_the_current_tab_run_and_lease() {
    let mut r = Recorder::new();
    let run = support::RUN.to_string();
    let routes = r.routes.clone();
    assert!(r.status("")["unclaimed_epoch"].is_null());
    assert!(routes.may_edit(support::TAB, &run, Some("1"), None));
    assert!(!routes.may_edit("other", &run, Some("1"), None));
    assert!(!routes.may_edit(support::TAB, &support::OLD_RUN.to_string(), Some("1"), None));
    assert!(!routes.may_edit(support::TAB, &run, None, Some("1")));
    assert!(!routes.may_edit(support::TAB, &run, None, None));
    assert!(!routes.may_edit(support::TAB, &run, Some("1"), Some("1")));
    for bad in ["", "+1", "1.0", "18446744073709551617"] {
        assert!(!routes.may_edit(support::TAB, &run, Some(bad), None));
    }
    // Ordinary settings changes do not end control.
    r.accept("edit", json!("discard"));
    assert!(routes.may_edit(support::TAB, &run, Some("1"), None));
    drop(r.owner);
    assert!(!routes.may_edit(support::TAB, &run, Some("1"), None));
}

#[test]
fn live_edits_cannot_use_an_old_snapshot_or_a_replayed_receipt() {
    let mut r = Recorder::new();
    let routes = r.routes.clone();
    let run = support::RUN.to_string();
    let allowed = |tab, lease| routes.may_edit(tab, &run, Some(lease), None);
    let takeover = json!({
        "client":support::TAB, "id":"renew", "version":r.status("")["version"], "request":"take-over"
    });
    let copy = r.tuning.clone();
    let held = routes.published.lock().unwrap();
    let receipt = r.send(&takeover);
    assert_eq!(receipt["lease"]["number"], "2");
    assert!(!allowed(support::TAB, "1"));
    drop(held);
    // The owner replied even though the old snapshot is still published.
    assert_eq!(r.status("")["version"], takeover["version"]);
    assert!(!allowed(support::TAB, "1"));
    assert!(!allowed(support::TAB, "2"));
    assert!(copy.live_control().lease().is_some());
    r.turn();
    assert!(allowed(support::TAB, "2"));
    let other = json!({
        "client":"other", "id":"claim", "version":receipt["version"], "request":"take-over"
    });
    assert_eq!(r.send(&other)["lease"]["number"], "3");
    assert_eq!(r.send(&takeover), receipt);
    assert!(!allowed(support::TAB, "2"));
    assert!(allowed("other", "3"));

    r.tuning.stop();
    assert!(!allowed("other", "3"));
    r.turn();
    assert!(!allowed("other", "3"));
}

#[test]
fn live_edits_cannot_cross_two_periods_without_a_controller() {
    let (rig, _restart) = support::Rig::starting();
    let mut r = Recorder::with_tuning(rig.tuning);
    let routes = r.routes.clone();
    let run = support::RUN.to_string();
    let allowed = |epoch| routes.may_edit("viewer", &run, None, Some(epoch));
    let before = r.status("");
    assert_eq!(before["unclaimed_epoch"], "0");
    assert!(allowed("0"));
    assert!(!routes.may_edit("", &run, None, Some("0")));
    assert!(!routes.may_edit("viewer", &support::OLD_RUN.to_string(), None, Some("0")));
    let claim = json!({
        "client":support::TAB, "id":"claim", "version":before["version"], "request":"claim"
    });
    let held = routes.published.lock().unwrap();
    assert_eq!(r.send(&claim)["accepted"], true);
    drop(held);
    assert!(!allowed("0"));
    r.turn();
    let release = r.command("release", json!("release"));
    let held = routes.published.lock().unwrap();
    assert_eq!(r.send(&release)["accepted"], true);
    drop(held);
    assert!(!routes.may_edit(support::TAB, &run, Some("1"), None));
    r.turn();
    assert_eq!(r.status("")["unclaimed_epoch"], "1");
    assert!(!allowed("0"));
    assert!(allowed("1"));
    assert!(!routes.may_edit(support::TAB, &run, Some("1"), None));

    let reclaim = json!({
        "client":support::TAB, "id":"again", "version":r.status("")["version"], "request":"claim"
    });
    let receipt = r.send(&reclaim);
    assert_eq!(receipt["lease"]["number"], "2");
    assert!(!allowed("1"));
    assert!(!routes.may_edit(support::TAB, &run, Some("1"), None));
    assert!(routes.may_edit(support::TAB, &run, Some("2"), None));
    let mut release = r.command("again-release", json!("release"));
    release["lease"] = receipt["lease"].clone();
    assert_eq!(r.send(&release)["accepted"], true);
    assert!(!allowed("1"));
    assert!(allowed("2"));

    r.tuning.stop();
    assert!(!allowed("2"));
    r.turn();
    assert!(r.status("")["unclaimed_epoch"].is_null());
    assert!(!allowed("2"));
}

#[test]
fn a_full_mailbox_and_a_suspended_reader_cannot_hold_up_the_owner() {
    let mut r = Recorder::new();
    let body = r.command("one", json!("discard"));
    let replies: Vec<_> = (0..CAPACITY).map(|_| r.queue(&body)).collect();
    let post = request(Method::Post, "/api/tuning", body.to_string().into_bytes());
    assert_eq!(r.routes.answer(&post).unwrap().status(), 503);
    let routes = r.routes.clone();
    let held = routes.published.lock().unwrap();
    r.turn();
    let first = replies[0].try_recv().unwrap().unwrap();
    assert_ne!(held.status.version, first.version);
    assert!(replies[1].try_recv().is_err());
    drop(held);
    r.turn();
    assert_eq!(replies[1].try_recv().unwrap(), Ok(first));
    assert_eq!(r.status("one")["outcome"]["state"], "complete");
}

#[test]
fn malformed_commands_do_not_enter_the_mailbox() {
    let r = Recorder::new();
    let valid = r.command("id", json!("apply")).to_string();
    let stage = r.command("id", json!({"stage":r.status("")["draft"]}));
    let draft = stage.to_string();
    assert!(protocol::parse(draft.as_bytes()).is_some());

    // All values have the right types. Even swapping gain and black level
    // leaves a plausible camera, so the field names are essential.
    let positional = |path: &str, fields: &[&str]| {
        let mut command = stage.clone();
        let value = command.pointer_mut(path).unwrap();
        *value = Value::Array(fields.iter().map(|field| value[*field].clone()).collect());
        command.to_string()
    };
    for body in [
        positional("", &["client", "id", "version", "lease", "request"]),
        positional("/version", &["run", "number"]),
        positional("/lease", &["run", "number"]),
        positional(
            "/request/stage",
            &[
                "pixel_format",
                "frame_rate_hz",
                "pre_trigger_frames",
                "post_trigger_frames",
                "cameras",
            ],
        ),
        positional(
            "/request/stage/cameras/camera1",
            &[
                "roi",
                "exposure_time_us",
                "black_level",
                "gain_db",
                "gamma",
                "reverse_horizontal",
                "reverse_vertical",
                "orientation_degrees",
            ],
        ),
        draft.replace("\"gain_db\":", "\"gain_db\":1,\"gain_db\":"),
        valid.replace("tab-a", &"å".repeat(33)),
        valid.replace("tab-a", ""),
        valid.replace("\"id\":", "\"id\":\"x\",\"id\":"),
        valid.replace("\"1\"", "1"),
        valid.replace("\"1\"", "\"18446744073709551616\""),
        valid.replace("apply", "edit-region"),
        r.command("id", json!({"edit-region": "camera5"}))
            .to_string(),
        r.command("id", json!({"end-region-edit": "camera1"}))
            .to_string(),
        valid.replace("apply", "unknown"),
        draft.replace("camera1", "camera2"),
        draft.replace("3000.0", "1e9999"),
        draft.replace("gain_db", "hardware_id"),
        "[".repeat(32000),
        valid + "{}",
    ] {
        let post = request(Method::Post, "/api/tuning", body.into_bytes());
        assert_eq!(r.routes.answer(&post).unwrap().status(), 400);
    }
    assert!(r.owner.inbox.try_recv().is_err());
}

#[test]
fn the_run_and_every_digit_of_a_counter_count() {
    let mut r = Recorder::new();
    let mut body = r.command("one", json!("lock"));
    body["lease"]["run"] = json!(support::OLD_RUN.to_string());
    assert_eq!(r.send(&body)["reason"], "NotInControl");
    body["version"]["run"] = body["lease"]["run"].clone();
    assert_eq!(r.send(&body)["reason"], "OtherRun");
    body["version"]["number"] = json!(u64::MAX.to_string());
    let command = protocol::parse(body.to_string().as_bytes())
        .unwrap()
        .command;
    let cam_recorder_tuning::Command::InControl { version, .. } = command else {
        panic!()
    };
    let receipt = protocol::receipt(Ok(Accepted {
        version,
        lease: None,
    }));
    assert_eq!(receipt["version"], body["version"]);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]
    #[test]
    fn three_tabs_keep_their_own_receipts(
        steps in prop::collection::vec((0..3usize, 0..6u8, any::<bool>()), 1..60)
    ) {
        model(steps)?;
    }
}

fn model(steps: Vec<(usize, u8, bool)>) -> Result<(), TestCaseError> {
    let mut r = Recorder::new();
    let mut version = 4u64;
    let mut lease = 1u64;
    let mut held = [1, 0, 0];
    let mut controller = Some(0);
    let mut history: Vec<(Value, Value)> = vec![];
    let counter = |n: u64| json!({"run":support::RUN.to_string(),"number":n.to_string()});
    for (i, (tab, kind, late)) in steps.into_iter().enumerate() {
        if kind == 0 && !history.is_empty() {
            let (body, receipt) = &history[i % history.len()];
            prop_assert_eq!(r.send(body), receipt.clone());
            continue;
        }
        let name = [support::TAB, "b", "c"][tab];
        let edit = match kind {
            1 => json!("take-over"),
            2 => json!("claim"),
            3 => json!("release"),
            4 => json!({"copy": "camera1.gain_db"}),
            5 => json!({"reset": "camera2.gain_db"}),
            _ => json!("discard"),
        };
        let claim = matches!(kind, 1 | 2);
        let mut body = json!({
            "client": name, "id": i.to_string(), "request": edit,
            "version": counter(version - u64::from(late))
        });
        if !claim {
            body["lease"] = counter(held[tab]);
        }
        let allowed =
            !late && (kind == 1 || controller == Some(tab) || kind == 2 && controller.is_none());
        let receipt = if i % 2 == 0 {
            drop(r.queue(&body));
            r.turn();
            r.send(&body)
        } else {
            r.send(&body)
        };
        prop_assert_eq!(&receipt["accepted"], allowed);
        if allowed {
            version += 1;
            if claim {
                lease += 1;
                held[tab] = lease;
                controller = Some(tab);
                prop_assert_eq!(&receipt["lease"], &counter(lease));
            } else if kind == 3 {
                controller = None;
            }
            history.push((body, receipt.clone()));
        }
        prop_assert_eq!(&receipt["version"], &counter(version));
        prop_assert_eq!(r.tuning.version().number, version);
        prop_assert!(r.action.is_none());
    }
    Ok(())
}
