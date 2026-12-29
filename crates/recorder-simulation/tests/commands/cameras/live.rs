//! Live in the recording command, including the real camera process and writers.

#[path = "../../../../preview/tests/live/page.rs"]
#[allow(dead_code, reason = "the preview tests use the other requests")]
pub(super) mod page;

use super::*;
use page::Page;
use std::net::{TcpListener, TcpStream};

pub(super) fn configured(preview: &str) -> Rig {
    let rig = Rig::recording();
    let mut file = File::options()
        .append(true)
        .open(&rig.session.config)
        .unwrap();
    writeln!(file, "[preview]\n{preview}").unwrap();
    rig
}

fn verified(rig: &Rig, child: Child) -> Value {
    let last = rig.finish(child, 0);
    assert_eq!(last["summary"]["saved_valid"], 1);
    assert_eq!(last["summary"]["accepted"], 1);
    check_images(last["artifact_paths"][0].as_str().unwrap());
    assert_eq!(rig.inspect()["outcome"], "complete");
    last["summary"].clone()
}

fn warning(rig: &Rig, mut child: Child, reason: &str) {
    let start = Instant::now();
    while !rig.output("stdout").contains(r#""event":"request""#) {
        if child.try_wait().unwrap().is_some() || start.elapsed() > page::PATIENCE {
            let _ = child.kill();
            child.wait().unwrap();
            panic!("{} {}", rig.output("stderr"), rig.output("stdout"));
        }
        thread::sleep(Duration::from_millis(5));
    }
    // Take the snapshot during capture. Shutdown would hide leaked workers.
    let threads = fs::read_dir(format!("/proc/{}/task", child.id()))
        .unwrap()
        .filter_map(|task| {
            match fs::read_to_string(task.unwrap().path().join("comm")) {
                Ok(name) => Some(name),
                // A short-lived worker can exit during the scan.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => panic!("{error}"),
            }
        })
        .collect::<Vec<_>>();
    signal(&child, Signal::INT);
    verified(rig, child);
    for name in threads {
        assert!(
            !matches!(name.trim(), "apply-check" | "tuning files" | "tuning-pool"),
            "Live failed but {} is running",
            name.trim()
        );
    }
    let log = rig.log();
    let message = &one(&log, "preview-failure")["message"];
    assert!(message.as_str().unwrap().contains(reason), "{message}");
    assert_eq!(
        one(&log, "acquisition-stopped")["preview_failure_message"],
        *message
    );
    assert!(!log.iter().any(|e| e["event"] == "preview-ready"));
    let shown = lines(rig.output("stdout").as_bytes());
    assert_eq!(one(&shown, "preview-failure")["message"], *message);
    ordered(&log, "preview-failure");
}

fn ordered(log: &[Value], preview: &str) {
    let at = |name| log.iter().position(|event| event["event"] == name).unwrap();
    assert!(at("acknowledgement-startup") < at(preview));
    assert!(at(preview) < at("lifecycle"));
    assert_eq!(one(log, "lifecycle")["state"], "arming");
    assert_eq!(log.last().unwrap()["event"], "shutdown-complete");
}

#[test]
fn memory_for_recording_alone_is_enough() {
    let mut rig = Rig::recording();
    rig.trigger();
    fs::write(
        rig.session.directory.path().join("waiting"),
        "MemAvailable: 1400000 kB\n",
    )
    .unwrap();
    let child = rig.with_stall(start("", &rig.session), "small memory");
    warning(&rig, child, "memory");
    let log = rig.log();
    let preflight = one(&log, "resource-preflight");
    assert_eq!(preflight["preview_worker_bytes"], 0);
    assert_eq!(preflight["player_bytes"], 0);
}

#[test]
fn a_player_shortage_still_allows_live_and_recording() {
    drop(TcpListener::bind("127.0.0.1:0").unwrap());
    let mut rig = configured("port = 0");
    rig.trigger();
    fs::write(
        rig.session.directory.path().join("waiting"),
        "MemAvailable: 2097152 kB\n",
    )
    .unwrap();
    let child = rig.with_stall(start("", &rig.session), "small memory");
    let log = live_without_player(&rig, child);
    assert_eq!(one(&log, "resource-preflight")["player_bytes"], 0);
    assert!(player_notice(&log).contains("memory"));
}

fn player_notice(log: &[Value]) -> &str {
    log.iter()
        .filter(|e| e["event"] == "notice")
        .filter_map(|e| e["message"].as_str())
        .find(|message| message.starts_with("Player unavailable:"))
        .expect("missing notice about unavailable playback")
}

fn live_without_player(rig: &Rig, child: Child) -> Vec<Value> {
    let port = port(rig);
    let state = page::get(port, "/api/state");
    assert_eq!(state.status, 200);
    assert!(state.json().get("player_id").is_none());
    let home = page::get(port, "/");
    assert!(
        !String::from_utf8(home.body)
            .unwrap()
            .contains("href=\"/player\"")
    );
    assert_eq!(page::get(port, "/api/collection").status, 404);
    wait_for(&rig.session, "request");
    signal(&child, Signal::INT);
    verified(rig, child);
    let log = rig.log();
    assert_eq!(
        one(&log, "resource-preflight")["preview_worker_bytes"],
        512 << 20
    );
    ordered(&log, "preview-ready");
    assert!(!log.iter().any(|e| e["event"] == "preview-failure"));
    log
}

pub(super) fn empty_player(port: u16) -> Option<String> {
    // A task or file limit can still prevent playback after memory preflight.
    let state = page::get(port, "/api/state");
    assert_eq!(state.status, 200);
    let state = state.json();
    let collection = page::get(port, "/api/collection");
    let Some(player) = state.get("player_id") else {
        assert_eq!(collection.status, 404);
        return None;
    };
    assert_eq!(collection.status, 200);
    let list = collection.json();
    assert_eq!(list["collection_id"], *player);
    assert_eq!(list["entries"], serde_json::json!([]));
    // Listing the collection also works while paused. An active Player
    // must reject a missing recording rather than defer the selection.
    let id = player.as_str().unwrap();
    let answer = page::post(port, &format!("/api/selection?id=1&collection_id={id}"));
    assert_eq!(answer.status, 422);
    Some(id.to_owned())
}

pub(super) fn selection_paused(port: u16, id: &str) {
    let answer = page::post(port, &format!("/api/selection?id=1&collection_id={id}"));
    assert_eq!(answer.status, 503);
    assert_eq!(answer.json()["error"], "playback is paused while recording");
}

pub(super) fn select_first(port: u16, id: &str) -> Value {
    select_first_for(port, id, &["camera1", "camera2"])
}

pub(super) fn select_first_for(port: u16, id: &str, cameras: &[&str]) -> Value {
    let start = Instant::now();
    let list = loop {
        let list = page::get(port, "/api/collection").json();
        if list["entries"]
            .as_array()
            .is_some_and(|entries| !entries.is_empty())
        {
            break list;
        }
        assert!(start.elapsed() < page::PATIENCE, "{list}");
        thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(list["entries"].as_array().unwrap().len(), 1);
    assert_eq!(list["collection_id"], id);
    let answer = page::post(port, &format!("/api/selection?id=1&collection_id={id}"));
    assert_eq!(answer.status, 200, "{}", answer.json());
    let selection = answer.json();
    assert_eq!(selection["collection_id"], id);
    assert_eq!(selection["recording_id"], "1");
    assert_eq!(selection["valid"], true, "{selection}");
    if cameras.len() == 1 {
        assert_eq!(selection["alignment"], "recorded");
    }
    let url = format!("/api/frame?collection_id={id}&recording_id=1&position=0&alignment=recorded");
    let (header, files) = page::get(port, &url).packet();
    assert_eq!(header["recording_id"], "1");
    let names = header["cameras"].as_array().unwrap().iter();
    assert!(
        names
            .map(|c| c["name"].as_str().unwrap())
            .eq(cameras.iter().copied())
    );
    assert_eq!(files.len(), cameras.len());
    assert!(files.iter().all(|file| file.starts_with(b"\x89PNG")));
    list["entries"][0]["path"].clone()
}

#[test]
fn the_player_sees_only_final_publications_and_pauses_for_the_writer() {
    drop(TcpListener::bind("127.0.0.1:0").unwrap());
    let rig = configured("port = 0");
    let (mut screen, _terminal, child, _) = rig.armed_keyboard(Some("wait for release"));
    let port = port(&rig);
    let player = empty_player(port);
    if player.is_some() {
        assert!(
            String::from_utf8(page::get(port, "/").body)
                .unwrap()
                .contains("href=\"/player\"")
        );
        assert_eq!(page::get(port, "/player").status, 200);
    }
    press(&mut screen);
    wait_for(&rig.session, "writer-start");
    if let Some(id) = &player {
        assert_eq!(
            page::get(port, "/api/collection").json()["entries"],
            serde_json::json!([])
        );
        selection_paused(port, id);
    }
    fs::write(rig.session.directory.path().join("waiting"), "").unwrap();
    wait_for(&rig.session, "writer-complete");
    wait_for(&rig.session, "capacity-released");
    let listed_path = player.map(|id| select_first(port, &id));
    signal(&child, Signal::INT);
    verified(&rig, child);
    let log = rig.log();
    let reserved = one(&log, "resource-preflight")["player_bytes"]
        .as_u64()
        .unwrap()
        > 0;
    if let Some(path) = listed_path {
        assert!(reserved);
        assert_eq!(path, one(&log, "writer-complete")["path"]);
    } else {
        let notice = player_notice(&log);
        if reserved {
            assert!(
                notice.contains("task") || notice.contains("file"),
                "{notice}"
            );
        } else {
            assert!(notice.contains("memory"), "{notice}");
        }
    }
}

/// The service itself is unlimited, but shares its parent with other users.
fn service(rig: &Rig, command: Command, remaining: u64) -> Command {
    let fixture = |name: &str, value: &str| {
        let path = rig.session.directory.path().join(name);
        fs::write(&path, value).unwrap();
        path
    };
    fixture("waiting", "0::/slice/service\n");
    let mut command = rig.stalled_command(command, "low memory limit");
    command
        .env(
            "GROUP_MOUNTS",
            fixture(
                "mountinfo",
                "10 1 0:11 / /sys/fs/cgroup/unified rw - cgroup2 cgroup rw\n",
            ),
        )
        .env(
            "SLICE_MAX",
            fixture("maximum", &format!("{}\n", (1 << 30) + remaining)),
        )
        .env("SLICE_CURRENT", fixture("used", "1073741824\n"))
        .env("UNLIMITED", fixture("unlimited", "max\n"));
    command
}

fn check_service(rig: &Rig, remaining: u64, ready: bool) -> Value {
    let check = rig.command(&["check", "--json", "--config", &rig.session.config]);
    let output = service(rig, check, remaining).output().unwrap();
    assert_eq!(output.status.success(), ready, "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["recording_resources"]["available_memory_bytes"],
        remaining
    );
    report
}

#[test]
fn check_and_record_refuse_a_service_that_cannot_fit_recording_alone() {
    for preview in ["enabled = false", "port = 0"] {
        let rig = configured(preview);
        let remaining = 1 << 30;
        let report = check_service(&rig, remaining, false);
        let reasons = &report["operations"]["record"]["reasons"];
        assert!(
            reasons.to_string().contains("exceeds available memory"),
            "{report}"
        );

        let child = rig.spawn(service(&rig, start("", &rig.session), remaining));
        let last = rig.finish(child, 1);
        assert!(
            last["message"]
                .as_str()
                .unwrap()
                .contains("exceeds available memory"),
            "{last}"
        );
        assert!(!rig.board().has_begun(Step::Open));
        assert!(!rig.session.directory.path().join("recordings").exists());
    }
}

#[test]
fn check_and_record_skip_preview_at_the_same_service_memory_limit() {
    let mut rig = configured("port = 0");
    rig.trigger();
    let remaining = 1400 << 20;
    let report = check_service(&rig, remaining, true);
    let resources = &report["recording_resources"];
    assert_eq!(resources["preview_worker_bytes"], 0);
    assert_eq!(resources["preview_worker_cpu_percent"], 0);
    let child = rig.spawn(service(&rig, start("", &rig.session), remaining));
    warning(&rig, child, "memory");
    let log = rig.log();
    assert_eq!(
        one(&log, "preview-failure")["message"],
        resources["preview_warning"]
    );
    assert_eq!(one(&log, "resource-preflight")["preview_worker_bytes"], 0);
}

// Simulate task headroom without changing any process limits.
fn with_spare_tasks(rig: &Rig, spare: u64) -> Child {
    let directory = rig.session.directory.path();
    let maximum = directory.join("pids.max");
    fs::write(directory.join("waiting"), "50\n").unwrap();
    fs::write(&maximum, format!("{}\n", 50 + spare)).unwrap();
    let mut command = start("", &rig.session);
    command.env("STALLED_PIDS_MAX", maximum);
    rig.with_stall(command, "low task limit")
}

#[test]
fn low_task_capacity_costs_only_the_preview() {
    let mut rig = configured("port = 0");
    rig.trigger();
    warning(&rig, with_spare_tasks(&rig, 0), "cgroup task limit");
}

// Writer helpers, listener and connections, image worker, tuning workers,
// and room for the rest of the recording.
const LIVE_TASKS: u64 = 8 + 33 + 1 + 3 + 32;

#[test]
fn live_must_leave_room_for_all_three_tuning_workers() {
    let mut rig = configured("port = 0");
    rig.trigger();
    warning(
        &rig,
        with_spare_tasks(&rig, LIVE_TASKS - 1),
        "cgroup task limit",
    );
}

#[test]
fn enough_tasks_for_live_but_not_the_player_reader() {
    drop(TcpListener::bind("127.0.0.1:0").unwrap());
    let mut rig = configured("port = 0");
    rig.trigger();
    let child = with_spare_tasks(&rig, LIVE_TASKS);
    let log = live_without_player(&rig, child);
    let notice = player_notice(&log);
    if one(&log, "resource-preflight")["player_bytes"] == 0 {
        // A tight memory limit can rule out the Player even earlier.
        assert!(notice.contains("memory"), "{notice}");
    } else {
        assert!(notice.contains("cgroup task limit"), "{notice}");
    }
}

#[test]
fn a_low_open_file_limit_costs_only_the_preview() {
    // At 68 the limit itself would suffice, but the recorder already has files open.
    for limit in ["--nofile=32", "--nofile=68"] {
        let mut rig = configured("port = 0");
        rig.trigger();
        warning(&rig, rig.limited(limit), "open file limit");
    }
}

#[test]
fn all_preview_connections_leave_room_to_finish_an_accepted_recording() {
    drop(TcpListener::bind("127.0.0.1:0").unwrap());
    let mut baseline = configured("enabled = false");
    baseline.trigger();
    let child = baseline.limited("--nofile=32");
    wait_for(&baseline.session, "request");
    signal(&child, Signal::INT);
    let expected = verified(&baseline, child);

    let mut rig = configured("port = 0");
    rig.trigger();
    let child = rig.limited("--nofile=96");
    let port = port(&rig);
    let connect = || TcpStream::connect(("127.0.0.1", port)).unwrap();
    // Occupy half the sockets during reservation and the rest during post-trigger
    // capture. No client sends anything, so the server keeps every socket open.
    let mut held: Vec<_> = (0..16).map(|_| connect()).collect();
    wait_for(&rig.session, "request");
    held.extend((0..16).map(|_| connect()));
    let refused = connect();
    refused.set_read_timeout(Some(page::PATIENCE)).unwrap();
    wait_for(&rig.session, "capacity-released");
    signal(&child, Signal::INT);
    let actual = verified(&rig, child);
    drop(held);
    assert_eq!(page::read(refused).status, 503);
    assert_eq!(actual, expected);
}

#[test]
fn a_stalled_preview_start_does_not_prevent_recording() {
    let mut rig = Rig::recording();
    rig.trigger();
    let child = rig.with_stall(start("", &rig.session), "preview start");
    warning(&rig, child, "timeout");
}

#[test]
fn a_busy_port_does_not_move_the_preview_or_cost_a_recording() {
    let occupied = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = occupied.local_addr().unwrap().port();
    let mut rig = configured(&format!("port = {port}"));
    rig.trigger();
    warning(&rig, rig.start(), &format!("port {port}"));
}

pub(super) fn port(rig: &Rig) -> u16 {
    let start = Instant::now();
    let ready: Value = loop {
        let output = rig.output("stdout");
        let mut events = output
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok());
        if let Some(ready) = events.find(|event| event["event"] == "preview-ready") {
            break ready;
        }
        assert!(start.elapsed() < page::PATIENCE);
        thread::sleep(Duration::from_millis(5));
    };
    let url = ready["url"].as_str().unwrap();
    let port = url
        .strip_prefix("http://127.0.0.1:")
        .unwrap()
        .strip_suffix('/')
        .unwrap();
    let host = fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
    assert_eq!(
        ready["ssh_forwarding"],
        format!("ssh -N -L {port}:127.0.0.1:{port} {}", host.trim())
    );
    port.parse().unwrap()
}

pub(super) fn watch(rig: &Rig) -> Page {
    watch_on(port(rig))
}

pub(super) fn watch_on(port: u16) -> Page {
    let mut page = Page::new(port, "watch");
    page.ask();
    page
}

fn images(page: &mut Page) {
    let (header, files) = page.images();
    assert_eq!(files.len(), 2);
    assert_eq!(header["cameras"][0]["name"], "camera1");
    assert_eq!(header["cameras"][1]["name"], "camera2");
    assert!(files.iter().all(|file| file.starts_with(b"\x89PNG")));
}

#[test]
fn every_image_survives_idle_busy_stalled_and_killed_clients() {
    // Check socket access before starting a process that waits for a signal.
    drop(TcpListener::bind("127.0.0.1:0").unwrap());
    let mut baseline = None;
    for mode in ["off", "idle", "four", "stalled", "killed"] {
        let enabled = mode != "off";
        let rig = configured(&format!("enabled = {enabled}\nport = 0"));
        let (mut screen, _terminal, child, _) = rig.armed_keyboard(None);
        let port = enabled.then(|| port(&rig));
        let mut pages = Vec::new();
        let mut held = Vec::new();
        if let Some(port) = port
            && mode != "idle"
        {
            for id in ["a", "b", "c", "d"] {
                let mut page = Page::new(port, id);
                images(&mut page);
                pages.push(page);
            }
        }
        press(&mut screen);
        wait_for(&rig.session, "request");
        match mode {
            "four" => {
                for _ in 0..4 {
                    let answers: Vec<_> = pages.iter().map(Page::send).collect();
                    for (page, stream) in pages.iter_mut().zip(answers) {
                        page.take(&page::read(stream));
                    }
                }
            }
            "stalled" => {
                held.extend(pages.iter().map(Page::send));
                held.push(TcpStream::connect(("127.0.0.1", port.unwrap())).unwrap());
            }
            "killed" => {
                for page in &pages {
                    drop(page.send());
                }
            }
            _ => {}
        }
        wait_for(&rig.session, "capacity-released");
        signal(&child, Signal::INT);
        let summary = verified(&rig, child);
        drop(held);
        assert_eq!(
            &summary,
            baseline.get_or_insert_with(|| summary.clone()),
            "{mode}"
        );
        let log = rig.log();
        assert_eq!(one(&log, "acquisition-stopped")["observation_losses"], 0);
        let preflight = one(&log, "resource-preflight");
        assert_eq!(
            preflight["preview_worker_bytes"],
            if enabled { 512 << 20 } else { 0 }
        );
        if enabled {
            ordered(&log, "preview-ready");
            assert_eq!(rig.output("stdout").matches("http://127.0.0.1:").count(), 1);
            assert!(TcpStream::connect(("127.0.0.1", port.unwrap())).is_err());
        } else {
            assert!(
                !log.iter()
                    .any(|e| e["event"].as_str().unwrap().starts_with("preview-"))
            );
        }
    }
}

pub(super) fn until(page: &mut Page, state: &str) {
    let start = Instant::now();
    while page.state["status"]["state"] != state {
        page.ask();
        assert!(start.elapsed() < page::PATIENCE, "{}", page.state);
    }
}

#[test]
fn a_slow_camera_close_never_leaves_the_page_armed() {
    let mut rig = configured("port = 0");
    rig.script.faults.push(PlannedFault::new(
        Step::Close,
        Fault::Slow(Duration::from_secs(1)),
    ));
    let child = rig.start();
    let mut page = watch(&rig);
    until(&mut page, "armed");
    signal(&child, Signal::INT);
    rig.wait_on_board(|board| board.has_begun(Step::Close));
    page.ask();
    assert_eq!(page.state["status"]["state"], "stopping");
    assert_eq!(page.state["is_over"], false);
    assert!(!rig.board().closed);
    rig.finish(child, 0);
}

#[test]
fn the_page_reports_refusal_and_saving_until_the_writer_finishes() {
    writer_refusal(true);
}

#[test]
fn the_page_keeps_the_capacity_at_refusal_after_the_slot_is_free() {
    writer_refusal(false);
}

fn writer_refusal(stop_while_busy: bool) {
    drop(TcpListener::bind("127.0.0.1:0").unwrap());
    let rig = configured("port = 0");
    let (mut screen, _terminal, child, _) = rig.armed_keyboard(Some("wait for release"));
    let mut page = watch(&rig);
    until(&mut page, "armed");
    press(&mut screen);
    wait_for(&rig.session, "writer-start");
    press(&mut screen);
    wait_for_all(&rig.session, "request", 2);
    if stop_while_busy {
        signal(&child, Signal::INT);
        until(&mut page, "saving");
    } else {
        let start = Instant::now();
        while page.state["status"]["last_decline"].is_null() {
            page.ask();
            assert!(start.elapsed() < page::PATIENCE, "{}", page.state);
        }
    }
    for key in ["in_flight", "publishing", "capacity"] {
        assert_eq!(page.state["status"][key], 1);
    }
    let reason = "writer busy (1/1 in flight at refusal)";
    assert_eq!(page.state["status"]["last_decline"], reason);
    fs::write(rig.session.directory.path().join("waiting"), "").unwrap();
    if !stop_while_busy {
        wait_for(&rig.session, "capacity-released");
        until(&mut page, "armed");
        assert_eq!(page.state["status"]["in_flight"], 0);
        assert_eq!(page.state["status"]["publishing"], 0);
        assert_eq!(page.state["status"]["capacity"], 1);
        assert_eq!(page.state["status"]["last_decline"], reason);
        signal(&child, Signal::INT);
    }
    while page.state["is_over"] != true {
        page.ask();
    }
    let summary = verified(&rig, child);
    assert_eq!(page.state["outcome"]["title"], "Stopped by operator");
    assert_eq!(page.state["outcome"]["rejected"], summary["rejected"]);
}
