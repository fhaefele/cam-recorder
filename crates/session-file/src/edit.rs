//! Which values of a session file have to change.

use std::{collections::BTreeSet, time::SystemTime};

use cam_recorder_config::{AppliedSession, Session, Tables};
use cam_recorder_model::UtcTime;

use crate::document::Document;

const COMMON: &str = "camera";
const LAST_EDITED: &str = "# last edited:";

/// The file `text`, which means `before`, changed so that it means `applied`.
///
/// Values that stay the same keep their spelling, such as `"4 ms"`.
pub(crate) fn updated(
    text: &str,
    before: &Session,
    applied: &AppliedSession,
    at: SystemTime,
) -> String {
    let mut document = Document::new(text);
    let before = before.tables();
    camera_tables(&mut document, &before, applied);

    let applied = applied.tables();
    let mut rate_changed = false;
    for (table, key) in [
        ("hardware", "frame_rate_hz"),
        ("hardware", "pulse_width_us"),
        ("recording", "pre_trigger_frames"),
        ("recording", "post_trigger_frames"),
    ] {
        let value = &applied[table][key];
        let changed = before[table][key] != *value;
        rate_changed |= changed && key == "frame_rate_hz";
        // A duration is another number of frames at another rate.
        let duration = key.ends_with("_frames")
            && document
                .value(table, key)
                .is_some_and(|text| text.starts_with(['"', '\'']) && !text.contains("frames"));
        if changed || (rate_changed && duration) {
            document.set(table, key, value);
        }
    }
    document.set_comment(LAST_EDITED, &format!("{LAST_EDITED} {}", shown(at)));
    document.finish()
}

fn camera_tables(document: &mut Document<'_>, before: &Tables, applied: &AppliedSession) {
    let all = applied.tables();
    let compact = applied.compact_tables();
    let cameras = || applied.settings().cameras.keys().map(|name| name.as_str());
    let keys = cameras()
        .flat_map(|camera| all[camera].keys().copied())
        .chain(["pixel_format"])
        .filter(|key| *key != "hardware_id")
        .collect::<BTreeSet<_>>();

    for key in keys {
        // What a camera without a value of its own gets, if there is such a camera.
        let inherited = match before[COMMON].get(key) {
            Some(format) => Some(format),
            None => cameras()
                .find(|camera| document.value(camera, key).is_none())
                .map(|camera| &before[camera][key]),
        };
        match compact[COMMON].get(key) {
            Some(value) if inherited == Some(value) => {}
            Some(value) => document.set(COMMON, key, value),
            None if document.has_own_line(COMMON, key) => document.remove(COMMON, key),
            None => {}
        }
        for camera in cameras().filter(|_| key != "pixel_format") {
            let is_written = document.value(camera, key).is_some();
            let needed = compact[camera].contains_key(key);
            if is_written && !needed && document.has_own_line(camera, key) {
                document.remove(camera, key);
            } else if (is_written || needed)
                && !(is_written && before[camera][key] == all[camera][key])
            {
                document.set(camera, key, &all[camera][key]);
            }
        }
    }
}

fn shown(at: SystemTime) -> String {
    let UtcTime {
        year,
        month,
        day,
        hour,
        minute,
        second,
        ..
    } = at.into();
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}+00:00")
}
