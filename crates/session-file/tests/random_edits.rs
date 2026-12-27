//! Files in many layouts with random changes: the file read again gives the applied
//! settings, and everything that is no camera setting stays.

mod support;

use std::{collections::BTreeMap, fs, time::SystemTime};

use cam_recorder_config::{AppliedSession, TunedValues};
use cam_recorder_model::PixelFormat;
use cam_recorder_session_file::SessionFile;
use proptest::{prelude::*, sample::select};
use support::{applied, applied_with_pulse};

/// The layout of one table.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Layout {
    Header,
    Dotted,
    Braces,
}

/// Keys with the values as written, for each table.
type Written = Vec<(&'static str, String)>;

fn camera_values() -> impl Strategy<Value = Written> {
    let region = (0..4_i64, 0..4_i64, 1..4_i64, any::<bool>()).prop_map(|(x, y, size, long)| {
        let (width, height) = (size * 64, size * 32);
        if long {
            format!("[\n  {x}, # from the left\n  {y},\n  {width}, {height}, # size\n]")
        } else {
            format!("[{x},{y} , {width},{height}]")
        }
    });
    let maybe = |values: &'static [&'static str]| proptest::option::of(select(values));
    (
        proptest::option::of(region),
        maybe(&["\"2 ms\"", "2000", "2_000.0", "0x7d0", "'350 us'"]),
        maybe(&["0", "3.5", "\"3.5 dB\"", "6"]),
        maybe(&["-0.0", "0.0", "-12", "1e1"]),
        maybe(&["true", "false"]),
        maybe(&["90", "\"90 deg\"", "0"]),
    )
        .prop_map(|(roi, exposure, gain, black, reverse, orientation)| {
            let text = |value: Option<&str>| value.map(str::to_owned);
            [
                ("roi", roi),
                ("exposure_time_us", text(exposure)),
                ("gain_db", text(gain)),
                ("black_level", text(black)),
                ("reverse_vertical", text(reverse)),
                ("orientation_degrees", text(orientation)),
            ]
            .into_iter()
            .filter_map(|(key, value)| Some((key, value?)))
            .collect()
        })
}

prop_compose! {
    /// A session file and whether tables are written with headers only.
    fn file()(
        common in proptest::option::of(camera_values()),
        cameras in proptest::collection::vec(camera_values(), 2..=4),
        layouts in proptest::collection::vec(
            select(&[Layout::Header, Layout::Header, Layout::Dotted, Layout::Braces][..]), 7),
        format in proptest::option::of(select(&["\"Mono8\"", "'Mono12'"][..])),
        rate in select(&["100", "\"62.5 Hz\"", "119.88"][..]),
        window in select(&[("40", "85"), ("\"0.5 s\"", "\"7 frames\""), ("0", "\"250 ms\"")][..]),
        comments in any::<u16>(),
        spelling in any::<[bool; 4]>(),
        order in Just((0..7).collect::<Vec<usize>>()).prop_shuffle(),
    ) -> (String, bool) {
        let [windows_lines, last_line_open, edited, quoted] = spelling;
        let mut common = common;
        // A region is needed.
        if cameras.iter().any(|camera| !camera.iter().any(|(key, _)| *key == "roi")) {
            let common = common.get_or_insert_default();
            if !common.iter().any(|(key, _)| *key == "roi") {
                common.push(("roi", "[0, 0, 128, 64]".into()));
            }
        }
        if let (Some(common), Some(format)) = (&mut common, format) {
            common.insert(0, ("pixel_format", format.into()));
        }
        let mut tables: Vec<(String, Written)> = vec![
            ("hardware".into(), vec![
                ("board_serial", "\"b # 7\"".into()),
                ("frame_rate_hz", rate.into()),
                ("pulse_width_us", "\"4 us\"".into()),
            ]),
            ("recording".into(), vec![
                ("directory", "'''data'''".into()),
                ("pre_trigger_frames", window.0.into()),
                ("post_trigger_frames", window.1.into()),
                ("filename", "\"<date>_<recording:4>\"".into()),
            ]),
        ];
        tables.extend(common.map(|common| ("camera".into(), common)));
        for (number, mut camera) in cameras.into_iter().enumerate() {
            let at = camera.len() / 2;
            camera.insert(at, ("hardware_id", format!("\"cam-{number}\"")));
            tables.push((format!("camera{}", number + 1), camera));
        }

        let mut comment = 0;
        let mut commented = |line: String| {
            comment += 1;
            if comments >> (comment % 16) & 1 == 1 {
                format!("# note {comment}\n{line} # remark {comment}\n")
            } else {
                format!("{line}\n")
            }
        };
        let (mut above, mut below) = (commented("schema_version = 2".into()), String::new());
        if edited {
            above = format!("# last edited: 2020-01-01T00:00:00+01:00\n{above}");
        }
        let mut headers_only = true;
        for index in order.into_iter().filter(|index| *index < tables.len()) {
            let (table, values) = &tables[index];
            let key = |key: &str| if quoted { format!("\"{key}\"") } else { key.to_owned() };
            headers_only &= layouts[index] == Layout::Header;
            match layouts[index] {
                Layout::Header => {
                    below += &commented(format!("\n[{table}]"));
                    for (name, value) in values {
                        below += &commented(format!("{} = {value}", key(name)));
                    }
                }
                Layout::Dotted => for (name, value) in values {
                    above += &commented(format!("{table} . {} = {value}", key(name)));
                },
                Layout::Braces => {
                    let values: Vec<_> =
                        values.iter().map(|(name, value)| format!("{}={value}", key(name))).collect();
                    above += &commented(format!("{table} = {{ {} }}", values.join(" , ")));
                }
            }
        }
        let mut text = above + &below;
        if last_line_open {
            text.truncate(text.trim_end().len());
        }
        if windows_lines {
            text = text.replace('\n', "\r\n");
        }
        (text, headers_only)
    }
}

/// Random numbers for new values, which are often equal for several cameras and often
/// the old ones.
#[derive(Clone, Debug)]
struct Change {
    cameras: Vec<[u8; 5]>,
    shared: [u8; 3],
}

fn change() -> impl Strategy<Value = Change> {
    let cameras = proptest::collection::vec(any::<[u8; 5]>(), 4);
    (cameras, any::<[u8; 3]>()).prop_map(|(cameras, shared)| Change { cameras, shared })
}

impl Change {
    fn make(&self, values: &mut TunedValues) {
        let choose = |random: u8, new: &[f64], old: f64| {
            *new.get(usize::from(random) % (new.len() * 2))
                .unwrap_or(&old)
        };
        for (random, camera) in self.cameras.iter().zip(values.cameras.values_mut()) {
            camera.exposure_time_us =
                choose(random[0], &[2000.0, 350.0, 1e-5], camera.exposure_time_us);
            camera.gain_db = choose(random[1], &[3.5, 0.1 + 0.2], camera.gain_db);
            camera.black_level = choose(random[2], &[0.0, -0.0, 1e16], camera.black_level);
            if random[3] % 3 == 0 {
                camera.readout_region = [8.0, 8.0, 256.0, f64::from(random[3] % 2) + 9.0];
            }
            camera.reverse_vertical ^= random[4] % 4 == 0;
            camera.orientation_degrees = f64::from(random[4] % 2) * 90.0;
        }
        let [rate, window, format] = self.shared;
        values.frame_rate_hz = choose(rate, &[50.0, 119.880_119_88], values.frame_rate_hz);
        if window % 2 == 0 {
            values.pre_trigger_frames = window.into();
        }
        if format % 2 == 0 {
            values.pixel_format = PixelFormat::Mono10;
        }
    }
}

const TUNED: [&str; 11] = [
    "roi",
    "pixel_format",
    "exposure_time_us",
    "gain_db",
    "black_level",
    "gamma",
    "reverse_",
    "orientation_degrees",
    "frame_rate_hz",
    "pulse_width_us",
    "_trigger_frames",
];

/// The text of all comments, sorted, without what a save adds.
fn comments(text: &str) -> Vec<&str> {
    let mut comments: Vec<&str> = text
        .lines()
        .flat_map(|line| line.split("# ").skip(1).map(str::trim))
        .filter(|comment| !comment.starts_with("7\""))
        .filter(|comment| !comment.starts_with("last edited:") && !comment.ends_with(" was here"))
        .collect();
    comments.sort_unstable();
    comments
}

/// Lines that no change of a setting can touch, without their comments.
fn unrelated(text: &str) -> Vec<&str> {
    text.split_inclusive('\n')
        .filter(|line| !line.contains('{') && !TUNED.iter().any(|key| line.contains(key)))
        .filter(|line| line.contains(" = ") || line.starts_with('['))
        .map(|line| line.split(" # ").next().unwrap_or(line).trim_end())
        .collect()
}

/// The lines below each `[table]` by their key, without the line of the key itself.
type Lines = BTreeMap<(String, String), String>;

fn written_lines(text: &str) -> Lines {
    let mut table = String::new();
    let mut lines = Lines::new();
    let mut last = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix('[') {
            table = rest.split(']').next().unwrap().to_owned();
            last = None;
        } else if let Some((key, value)) = line.split_once(" = ")
            && !key.starts_with('#')
        {
            let key = (table.clone(), key.trim_matches('"').to_owned());
            lines.insert(key.clone(), value.to_owned());
            last = Some(key);
        } else if line.starts_with([' ', ']'])
            && let Some(key) = &last
        {
            // The next line of a region.
            *lines.get_mut(key).unwrap() += line;
        }
    }
    lines
}

proptest! {
    #[test]
    fn a_saved_file_means_the_applied_settings_and_keeps_the_rest(
        (text, headers_only) in file(),
        changes in proptest::collection::vec(change(), 1..4),
    ) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.toml");
        fs::write(&path, &text).unwrap();
        let mut file = SessionFile::read(&path).unwrap();
        for change in changes {
            let applied = applied(file.session(), |values| change.make(values));
            let before = fs::read_to_string(&path).unwrap();
            let next = file.save(&applied, SystemTime::now()).unwrap().file;
            let saved = fs::read_to_string(&path).unwrap();
            let read = SessionFile::read(&path).unwrap();
            prop_assert_eq!(&read, &next);
            prop_assert_eq!(read.session().canonical_json(), applied.canonical_json());

            prop_assert_eq!(comments(&saved), comments(&text), "{}", saved);
            let mut lines = unrelated(&saved).into_iter();
            for line in unrelated(&text) {
                prop_assert!(lines.any(|other| other == line), "{} is missing in {}", line, saved);
            }
            prop_assert_eq!(saved.contains("\r\n"), text.contains("\r\n"));
            if headers_only {
                check_places(&file, &applied, &before, &saved)?;
            }
            file = next;
        }
    }
}

/// A time in us close to the period of one of these rates.
fn close_to_a_period(rates: [f64; 2], random: u8) -> f64 {
    let period = 1e6 / rates[usize::from(random % 2)];
    match random / 2 % 4 {
        0 => period,
        1 => period.next_down(),
        2 => period.next_up(),
        _ => period / 2.0,
    }
}

proptest! {
    /// The board reports a rate that is almost the one in the file, and all times are
    /// close to their limit.
    #[test]
    fn a_saved_file_breaks_no_limit_that_the_cameras_met(
        rate in prop_oneof![1.0..900.0_f64, (1..900_u32).prop_map(f64::from)],
        noise in prop_oneof![-0.99e-9..0.99e-9_f64, -1e-15..1e-15_f64, 1.01e-9..2e-9_f64],
        exposures in any::<[u8; 2]>(),
        pulse in any::<u8>(),
        old_exposures in any::<bool>(),
    ) {
        let reported = rate * (1.0 + noise);
        let rates = [rate, reported];
        let times = exposures.map(|random| close_to_a_period(rates, random));
        let old = if old_exposures { times } else { [2000.0, 2000.0] };
        let text = format!(
            "schema_version = 2\n[hardware]\nboard_serial = \"b\"\nframe_rate_hz = {rate:?}\n\
             pulse_width_us = 4\n[recording]\ndirectory = \"data\"\n\
             pre_trigger_frames = \"0.5 s\"\npost_trigger_frames = 7\n\
             [camera]\nroi = [0, 0, 128, 64]\n\
             [camera1]\nhardware_id = \"cam-1\"\nexposure_time_us = {:?}\n\
             [camera2]\nhardware_id = \"cam-2\"\nexposure_time_us = {:?}\n",
            old[0], old[1],
        );
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.toml");
        fs::write(&path, &text).unwrap();
        let file = SessionFile::read(&path).unwrap();
        let pulse = close_to_a_period(rates, pulse);
        let applied = applied_with_pulse(file.session(), pulse, |values| {
            values.frame_rate_hz = reported;
            for (camera, time) in values.cameras.values_mut().zip(times) {
                camera.exposure_time_us = time;
            }
        });

        let saved = file.save(&applied, SystemTime::now()).unwrap().file;
        let read = SessionFile::read(&path).unwrap();
        prop_assert_eq!(&read, &saved);
        prop_assert!(read.has(&applied));
        let broken = |settings: &cam_recorder_config::Settings| -> Vec<String> {
            let errors = settings.timing_errors();
            errors.iter().map(|error| error.field().to_owned()).collect()
        };
        // The settings of the cameras are the ones that count, also if they break a limit.
        let allowed = broken(applied.settings());
        let found = broken(read.session().settings());
        prop_assert_eq!(&found, &allowed);

        // The rate is written only if it is needed.
        let mut with_old_rate = applied.settings().clone();
        with_old_rate.hardware.frame_rate_hz = rate;
        let is_kept = read.session().settings().hardware.frame_rate_hz == rate;
        if noise < 1e-9 && broken(&with_old_rate) == allowed {
            prop_assert!(is_kept);
        } else {
            prop_assert_eq!(is_kept, rate == reported);
        }
        let window = read.session().settings().recording.window;
        prop_assert_eq!(window, applied.settings().recording.window);
    }
}

/// Settings without a change stay as they are, and the others follow the majority.
fn check_places(
    file: &SessionFile,
    applied: &AppliedSession,
    before: &str,
    saved: &str,
) -> Result<(), TestCaseError> {
    let (old, new) = (file.session().tables(), applied.tables());
    let compact = applied.compact_tables();
    let (before, after) = (written_lines(before), written_lines(saved));
    let cameras: Vec<&str> = applied
        .settings()
        .cameras
        .keys()
        .map(|name| name.as_str())
        .collect();
    let mut tables = cameras.clone();
    tables.push("camera");
    for key in new["camera1"].keys().copied() {
        let is_changed = cameras
            .iter()
            .any(|camera| old[camera][key] != new[camera][key]);
        for table in &tables {
            let line = |lines: &Lines| lines.get(&((*table).to_owned(), key.to_owned())).cloned();
            let (was, is) = (line(&before), line(&after));
            if !is_changed {
                prop_assert_eq!(was, is, "{}.{} in {}", table, key, saved);
                continue;
            }
            let needed = compact[table].contains_key(key);
            // What applies as the default already is not written for a camera or for all.
            prop_assert!(
                is.is_some() == needed || (was.is_none() && is.is_none()),
                "{}.{} in {}",
                table,
                key,
                saved
            );
        }
    }
    Ok(())
}
