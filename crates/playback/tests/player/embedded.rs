use crate::{browser::Browser, synthetic::Recording};
use cam_recorder_events::{Event, EventBody, LogReader, SegmentRef, Validity, WriterComplete};
use cam_recorder_playback::{Player, Publications};
use cam_recorder_web::Method;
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
