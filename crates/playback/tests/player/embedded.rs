use crate::{browser::Browser, chromium::Chromium, synthetic::Recording};
use cam_recorder_events::{
    Event, EventBody, Fault, FaultEvidence, IntegrityFault, LogReader, SegmentRef, Validity,
    WriterComplete,
};
use cam_recorder_playback::{Player, Publications, page};
use cam_recorder_web::{Method, Response, Server};
use serde_json::json;
use std::sync::{Arc, RwLock};
use std::{fs, path::Path, time::Duration};

fn embedded() -> (Browser, Publications) {
    let (player, feed) = Player::embedded();
    (Browser { player }, feed)
}

fn events(recording: &Recording, path: &Path) -> [Event; 2] {
    let log = recording.log(path);
    let mut events =
        LogReader::new(log.as_bytes()).map(|entry| entry.content.unwrap().into_event().unwrap());
    [events.next().unwrap(), events.next().unwrap()]
}

fn completed(request: &Event, path: &Path) -> Event {
    Event {
        body: EventBody::WriterComplete(WriterComplete {
            segment: request.body.segment().unwrap().clone(),
            path: path.to_str().unwrap().into(),
            validity: Validity::Valid,
            uncompressed_bytes: 700,
            timing: None,
            write_duration_seconds: Duration::from_secs(1),
        }),
        ..request.clone()
    }
}

fn published(feed: &mut Publications, recording: &Recording, path: &Path) -> SegmentRef {
    let [hardware, request] = events(recording, path);
    let segment = request.body.segment().unwrap().clone();
    feed.observe(&hardware);
    feed.observe(&request);
    feed.observe(&completed(&request, path));
    feed.published(path, &path.metadata().unwrap(), &segment);
    segment
}

#[test]
fn the_player_never_searches_the_directory_or_uses_the_log_beside_a_publication() {
    let (browser, mut feed) = embedded();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("first.h5");
    let recording = Recording::simple(4);
    recording.write(&path);
    let [hardware, request] = events(&recording, &path);
    feed.observe(&hardware);
    feed.observe(&request);
    let mut other = Recording::simple(7);
    other.cameras[0].width += 2;
    let unrelated = directory.path().join("other.h5");
    other.write_with_log(&unrelated);
    let [mut replacement, _] = events(&other, &unrelated);
    replacement.acquisition_index = std::num::NonZeroU64::new(2).unwrap();
    replacement.configuration_revision = 1;
    feed.observe(&replacement);
    assert!(browser.recording().is_null());
    assert!(browser.names().is_empty());
    let complete = completed(&request, &path);
    feed.observe(&complete);
    assert!(browser.names().is_empty());
    let segment = complete.body.segment().unwrap();
    feed.published(&path, &path.metadata().unwrap(), segment);
    assert_eq!(browser.names(), [("first.h5".into(), "ready".into())]);
    assert_eq!(browser.select("1").unwrap()["alignment"], "timestamps");
    let picture = browser
        .frame("1", 3, "timestamps")
        .unwrap()
        .picture(0)
        .unwrap();
    assert_eq!(picture.samples, recording.cameras[0].samples(4, 3));
    assert!(browser.select("2").is_err());
    assert!(browser.select(unrelated.to_str().unwrap()).is_err());
}

#[test]
fn a_replacement_before_the_first_request_or_after_selection_never_gets_an_id() {
    for selected in [false, true] {
        let (browser, mut feed) = embedded();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("one.h5");
        let other = directory.path().join("two.h5");
        let recording = Recording::simple(3);
        recording.write(&path);
        published(&mut feed, &recording, &path);
        if selected {
            browser.select("1").unwrap();
        }
        Recording::simple(7).write(&other);
        fs::rename(&other, &path).unwrap();
        assert!(browser.frame("1", 0, "recorded").is_err());
        assert_eq!(browser.names(), [("one.h5".into(), "failed".into())]);
        assert!(browser.select("2").is_err());
    }
}

#[test]
fn a_paused_or_slow_reader_does_not_hold_up_the_next_publication() {
    let (browser, mut feed) = embedded();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("first.h5");
    let recording = Recording::simple(9);
    recording.write(&path);
    published(&mut feed, &recording, &path);
    feed.pause(true);
    assert_eq!(browser.names().len(), 1);
    let select = || browser.send(Method::Post, "/api/selection", &[("id", "1")]);
    assert_eq!(select().status(), 503);
    feed.pause(false);
    let list = browser.list();
    let id = list["collection_id"].as_str().unwrap();
    let held = browser.send(
        Method::Get,
        "/api/frame",
        &[
            ("collection_id", id),
            ("recording_id", "1"),
            ("position", "0"),
            ("alignment", "timestamps"),
        ],
    );
    assert_eq!(held.status(), 200);
    let second = directory.path().join("damaged.h5");
    let mut invalid = Recording::simple(7);
    invalid.cameras[1].frames[4].is_lost = true;
    invalid.write(&second);
    published(&mut feed, &invalid, &second);
    assert_eq!(select().status(), 503);
    drop(held);
    assert_eq!(browser.names().len(), 2);
    assert_eq!(browser.select("2").unwrap()["valid"], false);
}

#[test]
fn exhausted_space_keeps_recent_publications_without_recycling_ids() {
    let (browser, mut feed) = embedded();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("one.h5");
    let recording = Recording::simple(1);
    recording.write(&path);
    let [hardware, request] = events(&recording, &path);
    let complete = completed(&request, &path);
    let metadata = path.metadata().unwrap();
    let segment = request.body.segment().unwrap();
    feed.observe(&hardware);
    // Reuse the metadata to exercise the listing limit without writing gigabytes.
    for _ in 0..2049 {
        feed.observe(&request);
        feed.observe(&complete);
        feed.published(&path, &metadata, segment);
    }
    let list = browser.list();
    assert_eq!(list["entries"].as_array().unwrap().len(), 2048);
    assert!(
        list["directory_error"]
            .as_str()
            .unwrap()
            .contains("omitted")
    );
    assert!(browser.select("1").is_err());
    assert_eq!(browser.select("2049").unwrap()["alignment"], "timestamps");
}

#[test]
fn the_writer_completion_and_the_original_file_identity_are_both_required() {
    let (browser, mut feed) = embedded();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("one.h5");
    let other = directory.path().join("two.h5");
    let recording = Recording::simple(4);
    recording.write(&path);
    Recording::simple(8).write(&other);
    let [hardware, request] = events(&recording, &path);
    let segment = request.body.segment().unwrap();
    feed.observe(&hardware);
    feed.observe(&request);
    feed.published(&path, &path.metadata().unwrap(), segment);
    assert!(browser.names().is_empty());
    feed.observe(&completed(&request, &path));
    // The genuine name has been moved and another file took its place
    // before the HTTP worker had ever visited the directory.
    feed.published(&other, &path.metadata().unwrap(), segment);
    assert!(browser.select("1").is_err());
    feed.observe(&request);
    feed.observe(&completed(&request, &path));
    feed.published(&other, &other.metadata().unwrap(), segment);
    assert!(
        browser
            .select("2")
            .unwrap_err()
            .contains("accepted request")
    );
}

fn invalidation(request: &Event) -> Event {
    Event {
        body: EventBody::IntegrityFault(Box::new(IntegrityFault {
            segment: request.body.segment().cloned(),
            fault: Fault {
                reason: "synthetic mismatch".into(),
                evidence: FaultEvidence::InvalidObservation {},
            },
        })),
        ..request.clone()
    }
}

#[test]
fn the_session_can_invalidate_a_valid_file_before_or_after_publication() {
    for before in [true, false] {
        let (browser, mut feed) = embedded();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("first.h5");
        let recording = Recording::simple(4);
        recording.write(&path);
        let [hardware, request] = events(&recording, &path);
        let fault = invalidation(&request);
        feed.observe(&hardware);
        feed.observe(&request);
        if before {
            feed.observe(&fault);
        }
        feed.observe(&completed(&request, &path));
        feed.published(
            &path,
            &path.metadata().unwrap(),
            request.body.segment().unwrap(),
        );
        let opened = browser.select("1").unwrap();
        assert_eq!(opened["valid"], !before);

        let held = browser.send(Method::Get, "/api/collection", &[]);
        feed.pause(true);
        if !before {
            feed.observe(&fault);
        }
        let verdict = browser
            .json(
                Method::Get,
                "/api/publication",
                &[
                    ("collection_id", opened["collection_id"].as_str().unwrap()),
                    ("recording_id", "1"),
                ],
            )
            .unwrap();
        assert!(
            verdict["invalidation"]
                .as_str()
                .unwrap()
                .contains("synthetic mismatch")
        );
        drop(held);

        let mut next = hardware;
        next.acquisition_index = std::num::NonZeroU64::new(2).unwrap();
        feed.observe(&next);
        feed.pause(false);
        assert_eq!(browser.recording()["valid"], false);
        let other = directory.path().join("second.h5");
        recording.write(&other);
        published(&mut feed, &recording, &other);
        assert_eq!(browser.select("2").unwrap()["valid"], true);
        let reopened = browser.select("1").unwrap();
        assert_eq!(reopened["valid"], false);
        assert_eq!(reopened["invalidation"], verdict["invalidation"]);
    }
}

fn open_player(player: Player, stall_poll: bool) -> (Chromium, cam_recorder_web::RunningServer) {
    let server = Server::bind(0).unwrap();
    let url = format!("{}player", server.url());
    let running = server
        .start(move |req| match req.path.as_str() {
            "/player" => page(req),
            "/api/state" => Response::json(&json!({
                "player_id": player.collection_id(),
                "status": {"state":"armed", "warnings":[]}
            })),
            "/api/publication" if stall_poll => Response::error(503, "busy"),
            _ => player
                .answer(req)
                .unwrap_or_else(|| Response::error(404, "not found")),
        })
        .unwrap();
    let mut browser = Chromium::start();
    browser.open(&url);
    (browser, running)
}

#[test]
#[ignore = "needs a Chromium"]
fn the_first_selection_retries_a_long_pause_then_shows_a_late_fault() {
    let (player, mut feed) = Player::embedded();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("first.h5");
    let recording = Recording::simple(4);
    recording.write(&path);
    let (mut browser, running) = open_player(player, false);
    feed.pause(true);
    published(&mut feed, &recording, &path);
    browser
        .wait_for("document.querySelector('#collection-error').textContent.includes('no answer')");
    feed.pause(false);
    browser.wait_for("document.title === 'first.h5 · Player'");
    browser.wait_for("document.querySelector('#status').textContent.includes('Paused')");
    let [_, request] = events(&recording, &path);
    feed.observe(&invalidation(&request));
    browser.wait_for(
        "document.querySelector('#session-verdict').textContent.includes('synthetic mismatch')",
    );
    browser.wait_for("document.querySelector('#status').textContent.includes('Invalid recording')");
    assert!(running.stop(Duration::from_secs(1)));
}

#[test]
#[ignore = "needs a Chromium"]
fn an_alignment_retry_shows_invalidation_even_when_the_publication_poll_stalls() {
    let (player, mut feed) = Player::embedded();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("diagnostic.h5");
    let recording = Recording::simple(4);
    recording.write(&path);
    let [mut hardware, request] = events(&recording, &path);
    let EventBody::HardwareConfiguration(report) = &mut hardware.body else {
        unreachable!()
    };
    for facts in report.cameras.values_mut() {
        facts["camera"]["sensor_readout_time_us"] = json!(null);
    }
    feed.observe(&hardware);
    feed.observe(&request);
    feed.observe(&completed(&request, &path));
    feed.published(
        &path,
        &path.metadata().unwrap(),
        request.body.segment().unwrap(),
    );

    let (mut browser, running) = open_player(player, true);
    browser.wait_for("document.title === 'diagnostic.h5 · Player'");
    browser.click("#show-recorded");
    browser.wait_for("document.querySelector('#status').textContent.includes('Paused')");
    browser.click("#about");
    browser
        .wait_for("document.querySelector('#session-verdict').textContent.includes('no answer before the time limit')");
    feed.observe(&invalidation(&request));
    browser.click("#align-again");
    browser.wait_for(
        "!document.querySelector('#session-verdict').hidden &&
         document.querySelector('#session-verdict').textContent.includes('synthetic mismatch')",
    );
    // The failed retry temporarily reports the alignment error in the
    // transport bar. The verdict must outlast it and the next position.
    browser
        .wait_for("document.querySelector('#validity').textContent.includes('synthetic mismatch')");
    browser.press("ArrowRight");
    browser.wait_for("document.querySelector('#status').textContent.includes('Invalid recording')");
    assert_eq!(
        browser.run("document.querySelector('#session-verdict').hidden"),
        false
    );
    assert!(running.stop(Duration::from_secs(1)));
}

#[test]
#[ignore = "needs a Chromium"]
fn an_empty_tab_never_adopts_another_run_when_status_stalls() {
    let (player, _first) = Player::embedded();
    let id = player.collection_id().to_owned();
    let current = Arc::new(RwLock::new(player));
    let reader = Arc::clone(&current);
    let server = Server::bind(0).unwrap();
    let url = format!("{}player", server.url());
    let running = server
        .start(move |req| {
            let player = reader.read().unwrap();
            match req.path.as_str() {
                "/player" => page(req),
                "/api/state" if player.collection_id() == id => Response::json(&json!({
                    "player_id": id,
                    "status": {"state":"armed", "warnings":[]}
                })),
                "/api/state" => Response::error(503, "busy"),
                _ => player
                    .answer(req)
                    .unwrap_or_else(|| Response::error(404, "not found")),
            }
        })
        .unwrap();
    let mut browser = Chromium::start();
    browser.open(&url);
    let (next, mut second) = Player::embedded();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("another.h5");
    let recording = Recording::simple(4);
    recording.write(&path);
    published(&mut second, &recording, &path);
    *current.write().unwrap() = next;
    browser.wait_for(
        "document.querySelector('#watch-status').textContent.includes('Recorder restarted')",
    );
    browser
        .wait_for("document.querySelector('#recorder-status').textContent.includes('unavailable')");
    assert_eq!(
        browser.run("document.querySelector('#recordings').value"),
        ""
    );
    assert_eq!(browser.run("document.title.includes('another.h5')"), false);
    assert!(running.stop(Duration::from_secs(1)));
}
