//! Which values of a session file have to change.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::SystemTime,
};

use cam_recorder_config::{AppliedSession, Session, Tables, is_same_frame_rate};
use cam_recorder_model::UtcTime;

use crate::document::Document;

const COMMON: &str = "camera";
const FORMAT: &str = "pixel_format";

/// The file `text`, which means `session`, changed so that it means `applied`.
///
/// Values that stay the same keep their spelling, such as `"4 ms"`.
pub(crate) fn updated(
    text: &str,
    session: &Session,
    applied: &AppliedSession,
    at: SystemTime,
) -> String {
    let mut document = Document::new(text);
    let before = session.tables();
    camera_tables(&mut document, &before, applied);

    let rates = (
        session.settings().hardware.frame_rate_hz,
        applied.settings().hardware.frame_rate_hz,
    );
    let applied = applied.tables();
    let mut rate_changed = false;
    for (table, key) in [
        ("hardware", "frame_rate_hz"),
        ("hardware", "pulse_width_us"),
        ("recording", "pre_trigger_frames"),
        ("recording", "post_trigger_frames"),
    ] {
        let value = &applied[table][key];
        let mut changed = before[table][key] != *value;
        if key == "frame_rate_hz" {
            changed = !is_same_frame_rate(rates.0, rates.1);
            rate_changed = changed;
        }
        // A duration is another number of frames at another rate.
        let duration = key.ends_with("_frames")
            && document
                .value(table, key)
                .is_some_and(|text| text.starts_with(['"', '\'']) && !text.contains("frames"));
        if changed || (rate_changed && duration) {
            document.set(table, key, value);
        }
    }
    document.set_last_edit(&shown(at));
    document.finish()
}

/// Writes the keys whose value changed for a camera, and leaves all others alone.
///
/// The value that more than half of the cameras share goes to the common table, and
/// every camera with another one has its own.
fn camera_tables(document: &mut Document<'_>, before: &Tables, applied: &AppliedSession) {
    let all = applied.tables();
    let compact = applied.compact_tables();
    let cameras: Vec<&str> = applied
        .settings()
        .cameras
        .keys()
        .map(|name| name.as_str())
        .collect();
    if before[COMMON][FORMAT] != all[COMMON][FORMAT] {
        document.set(COMMON, FORMAT, &all[COMMON][FORMAT]);
    }
    let keys: BTreeSet<&str> = cameras
        .iter()
        .flat_map(|camera| all[camera].keys().copied())
        .filter(|key| {
            cameras
                .iter()
                .any(|camera| before[camera][key] != all[camera][key])
        })
        .collect();

    for key in keys {
        // What a camera without a value of its own gets, if there is such a camera.
        let inherited = cameras
            .iter()
            .find(|camera| document.value(camera, key).is_none())
            .map(|camera| &before[camera][key]);
        // The value goes to another table as somebody wrote it, such as `"4 ms"`.
        let written: BTreeMap<&str, &str> = cameras
            .iter()
            .filter_map(|camera| Some((before[camera][key].as_str(), document.value(camera, key)?)))
            .chain(
                inherited
                    .map(String::as_str)
                    .zip(document.value(COMMON, key)),
            )
            .filter(|(_, text)| !text.contains(['[', '\n']))
            .collect();
        let spelled = |value: &str| (*written.get(value).unwrap_or(&value)).to_owned();

        let shared = compact[COMMON].get(key);
        let inherited = match shared {
            Some(value) => {
                let is_kept = |old: &String| cameras.iter().any(|camera| all[camera][key] == *old);
                match inherited {
                    Some(old) if old == value => {}
                    // Its comment describes the setting, whose old value nobody has now.
                    Some(old) if !is_kept(old) => document.set(COMMON, key, &spelled(value)),
                    // It was written for a value that a camera keeps or nobody used.
                    _ => document.replace(COMMON, key, &spelled(value)),
                }
                shared
            }
            None if document.has_own_line(COMMON, key) => {
                document.remove(COMMON, key);
                None
            }
            None => inherited,
        };
        for camera in &cameras {
            let value = &all[camera][key];
            if document.value(camera, key).is_none() {
                if inherited != Some(value) {
                    document.set(camera, key, &spelled(value));
                }
            } else if shared == Some(value) && document.has_own_line(camera, key) {
                document.remove(camera, key);
            } else if before[camera][key] != *value {
                document.set(camera, key, value);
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
