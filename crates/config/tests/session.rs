//! What a session file means, as seen by the programs that use it.

use std::{
    collections::BTreeMap,
    num::NonZeroU64,
    path::Path,
    time::{Duration, UNIX_EPOCH},
};

use cam_recorder_config::{
    AppliedSession, CameraReadback, CameraSettings, ConfigError, DeclaredSession,
    MAX_DOCUMENT_BYTES, Readback, ReadbackError, RequestedSession,
};
use cam_recorder_model::{CameraName, PixelFormat, ReadoutRegion, RunId};
use proptest::prelude::*;

const TWO_CAMERAS: &str = include_str!("data/two-cameras.toml");
const EVERY_KEY: &str = include_str!("data/every-key.toml");

/// The two-camera session with `path = value` set, for example
/// `camera2.gain_db`. An empty value removes the key.
fn edited(edits: &[(&str, &str)]) -> String {
    let mut lines: Vec<String> = TWO_CAMERAS.lines().map(str::to_owned).collect();
    for (path, value) in edits {
        let (table, key) = path.split_once('.').unwrap();
        let header = format!("[{table}]");
        if !lines.contains(&header) {
            lines.push(header.clone());
        }
        let start = lines.iter().position(|line| *line == header).unwrap() + 1;
        let end = lines[start..]
            .iter()
            .position(|line| line.starts_with('['))
            .map_or(lines.len(), |length| start + length);
        let assignment = format!("{key} = ");
        if let Some(old) = (start..end).find(|index| lines[*index].starts_with(&assignment)) {
            lines.remove(old);
        }
        if !value.is_empty() {
            lines.insert(start, assignment + value);
        }
    }
    lines.join("\n")
}

fn parse(text: &str) -> Result<DeclaredSession, ConfigError> {
    DeclaredSession::parse(text.as_bytes())
}

fn requested(text: &str) -> RequestedSession {
    let declared = parse(text).unwrap();
    let directory = declared.directory().to_owned();
    declared.with_directory(&directory).unwrap()
}

fn accepted(edits: &[(&str, &str)]) -> DeclaredSession {
    parse(&edited(edits)).unwrap_or_else(|error| panic!("{edits:?}: {error}"))
}

fn refused(edits: &[(&str, &str)]) -> ConfigError {
    parse(&edited(edits)).expect_err(&format!("{edits:?}"))
}

fn pre_trigger_frames(frame_rate: &str, window: &str) -> u32 {
    let session = accepted(&[
        ("hardware.frame_rate_hz", frame_rate),
        ("recording.pre_trigger_frames", window),
    ]);
    session.settings().recording.window.pre_trigger_frames()
}

#[test]
fn gzip_defaults_to_one_and_preserves_explicit_levels() {
    let key = "recording.gzip_compression_level";
    let default = requested(TWO_CAMERAS);
    assert_eq!(default.settings().recording.gzip_compression_level, 1);
    assert_eq!(default, requested(&edited(&[(key, "1")])));
    for level in 0..=9 {
        let session = requested(&edited(&[(key, &level.to_string())]));
        let applied = session.applied(&readback()).unwrap();
        assert_eq!(applied.settings().recording.gzip_compression_level, level);
        let saved = applied.effective_toml();
        assert!(saved.contains(&format!("gzip_compression_level = {level}\n")));
        assert_eq!(requested(saved).canonical_json(), applied.canonical_json());
    }
}

#[test]
fn hash_and_json_equal_those_of_earlier_releases() {
    // Reproduce the earlier default explicitly.
    let session = requested(&edited(&[("recording.gzip_compression_level", "4")]));
    assert_eq!(
        session.canonical_json(),
        concat!(
            r#"{"camera":{"pixel_format":"Mono8"},"#,
            r#""camera1":{"black_level":0.0,"exposure_time_us":1000.0,"gain_db":0.0,"gamma":1.0,"#,
            r#""hardware_id":"cam-left","orientation_degrees":0,"reverse_horizontal":false,"#,
            r#""reverse_vertical":false,"roi":[16,32,800,600]},"#,
            r#""camera2":{"black_level":0.0,"exposure_time_us":1000.0,"gain_db":0.0,"gamma":1.0,"#,
            r#""hardware_id":"cam-right","orientation_degrees":0,"reverse_horizontal":false,"#,
            r#""reverse_vertical":false,"roi":[16,32,800,600]},"#,
            r#""hardware":{"applet":"Acq_QuadCXP12Area","board_serial":"board-7","#,
            r#""frame_rate_hz":125.0,"frame_trigger_output_enabled":false,"#,
            r#""frame_trigger_source":"internal","pulse_width_us":12.0},"#,
            r#""preview":{"enabled":true,"frame_rate_hz":30,"max_height":480,"max_width":640,"#,
            r#""port":8765,"worker_cpu_percent":100,"worker_memory_mib":512},"#,
            r#""recording":{"acknowledgement_board_index":0,"acknowledgement_pulse_ms":1.0,"#,
            r#""auto_recovery":true,"boundary_timeout_ms":1000.0,"#,
            r#""directory":"/srv/session/recordings","filename":"cam-<timestamp>-<recording:06>","#,
            r#""front_gpio_active_edge":"rising","front_gpio_debounce_ms":1.0,"#,
            r#""front_gpio_enabled":false,"gzip_compression_level":4,"keyboard_binding":"Ctrl+R","#,
            r#""keyboard_enabled":true,"post_trigger_frames":85,"pre_trigger_frames":40,"#,
            r#""recording_capacity":1,"writer_workers":1},"schema_version":2}"#
        )
    );
    assert_eq!(
        session.sha256(),
        "4039c5292c859b71adcb077b51fa80eecaa00b67e9aede483c1176f987c24346"
    );
    // Covers non-ASCII text, units, overrides, 1e-05, 1e+16 and -0.0.
    assert_eq!(
        requested(EVERY_KEY).sha256(),
        "5f1cfd9dd8df23c88b4cf49520cc9c14a09c72e7ddb5975625e020344e9fd476"
    );
}

#[test]
fn windows_are_rounded_from_the_exact_rate_and_duration() {
    assert_eq!(pre_trigger_frames("60", r#""25 ms""#), 2);
    assert_eq!(pre_trigger_frames("59.9999999999999999", r#""25 ms""#), 1);
    assert_eq!(
        pre_trigger_frames(r#""60.0000000000000001 fps""#, r#""25 ms""#),
        2
    );
    assert_eq!(pre_trigger_frames("60", r#""24.999999999999999999 ms""#), 1);
    assert_eq!(pre_trigger_frames("60", r#""8 ms""#), 0);
    assert_eq!(pre_trigger_frames("60", r#""17 frames""#), 17);
}

#[test]
fn a_readout_region_is_replaced_as_a_whole() {
    let session = accepted(&[("camera2.roi", "[4, 6, 120, 90]")]);
    let region = |camera| {
        let camera = &session.settings().cameras[&camera];
        camera.settings.readout_region.to_array()
    };
    assert_eq!(region(CameraName::Camera1), [16, 32, 800, 600]);
    assert_eq!(region(CameraName::Camera2), [4, 6, 120, 90]);

    for partial in ["[4]", "[4, 6, 120]", "{ x = 4 }", "4", "[4, 6, 120, 90.0]"] {
        let error = refused(&[("camera2.roi", partial)]);
        assert_eq!(error.field(), "camera2.roi", "{partial}");
    }
    assert_eq!(refused(&[("camera2.x", "4")]).field(), "camera2.x");
}

#[test]
fn an_unused_default_is_not_checked() {
    accepted(&[
        ("camera.roi", "[0, 0, 0, 0]"),
        ("camera1.roi", "[0, 0, 10, 20]"),
        ("camera2.roi", "[0, 0, 30, 40]"),
    ]);
}

#[test]
fn refused_keys_are_named_with_their_full_path() {
    for (path, value) in [
        ("hardware.color", "1"),
        ("hardware.frame_trigger_source", r#""external""#),
        ("hardware.applet", r#""Acq_Other""#),
        ("hardware.board_serial", ""),
        ("hardware.board_serial", "7"),
        ("hardware.frame_rate_hz", "nan"),
        ("hardware.frame_rate_hz", ""),
        ("hardware.pulse_width_us", "inf"),
        ("camera.hardware_id", r#""cam""#),
        ("camera.pixel_format", r#""Mono16""#),
        ("camera.exposure_time_us", r#""3 minutes""#),
        ("camera.gamma", r#""1""#),
        ("camera1.pixel_format", r#""Mono8""#),
        ("camera1.hardware_id", "12"),
        ("camera2.black_level", "nan"),
        ("camera2.gain_db", r#""6 db""#),
        ("camera2.reverse_vertical", "1"),
        // The same camera twice
        ("camera2.hardware_id", r#""cam-left""#),
        ("recording.boost_mode", "2"),
        ("recording.directory", ""),
        ("recording.directory", r#""a\u0000b""#),
        ("recording.filename", r#""../other""#),
        ("recording.filename", r#""take.incomplete""#),
        ("recording.keyboard_binding", r#""Ctrl+C""#),
        ("recording.keyboard_binding", r#""Ctrl+é""#),
        ("recording.front_gpio_active_edge", r#""both""#),
        ("recording.auto_recovery", r#""yes""#),
        ("recording.pre_trigger_frames", r#""1 frame""#),
        ("preview.enabled", "0"),
        ("preview.worker_memory_mib", r#""512 MB""#),
    ] {
        let error = refused(&[(path, value)]);
        assert_eq!(error.field(), path, "{path} = {value}");
        assert!(error.to_string().starts_with(path), "{error}");
        assert_eq!(error.diagnostic(), None, "{path} = {value}");
    }
}

#[test]
fn unknown_keys_are_all_listed() {
    let error = refused(&[("camera2.zoom", "1"), ("camera2.\"a b\"", "2")]);
    assert_eq!(
        error.to_string(),
        r#"camera2."a b", camera2.zoom are not supported keys"#
    );
    let error = parse(&format!("extra = 1\n{TWO_CAMERAS}")).unwrap_err();
    assert_eq!(error.to_string(), "extra is not a supported key");
    let error = parse(&format!("{TWO_CAMERAS}\n[camera5]\n")).unwrap_err();
    assert_eq!(error.field(), "camera5");
}

#[test]
fn messages_stay_short_for_absurd_files() {
    let many: String = (0..200_000).map(|n| format!("k{n} = 1\n")).collect();
    let error = parse(&format!("{many}{TWO_CAMERAS}")).unwrap_err();
    assert_eq!(error.field(), "k0");
    assert!(error.to_string().contains("and 199990 more"), "{error}");
    assert!(error.to_string().len() < 200);

    // Characters of one to four bytes
    for unit in ["k", "é", "…", "😀", "\\u0001"] {
        let error = refused(&[(&format!("camera2.\"{}\"", unit.repeat(100_000)), "1")]);
        assert!(error.field().starts_with("camera2."));
        assert!(error.field().contains('…'));
        assert!(error.to_string().len() < 600);
    }
}

#[test]
fn a_template_that_fails_for_a_later_recording_is_refused() {
    for template in [
        "take.h<recording>",
        "take.H<recording:1>",
        "a<recording>.h<recording>",
    ] {
        let error = refused(&[("recording.filename", &format!("\"{template}\""))]);
        assert_eq!(error.field(), "recording.filename");
        assert!(error.to_string().contains("5\""), "{error}");
    }
    for template in ["com<recording>", "LPT<recording>.x", "com<recording> .x"] {
        refused(&[("recording.filename", &format!("\"{template}\""))]);
    }
    for template in [
        "take.h<recording:02>",
        "com<recording:2>",
        "take.h<recording>x",
    ] {
        accepted(&[("recording.filename", &format!("\"{template}\""))]);
    }
}

#[test]
fn a_home_directory_is_not_guessed() {
    for directory in [r#""~/recordings""#, r#""~""#, r#""~other/x""#] {
        let error = refused(&[("recording.directory", directory)]);
        assert_eq!(error.field(), "recording.directory");
    }
    accepted(&[("recording.directory", r#""recordings/~old""#)]);
}

#[test]
fn the_acknowledgement_pulse_must_fit_the_camera_protocol() {
    let field = "recording.acknowledgement_pulse_ms";
    accepted(&[(field, r#""18446744073709551615 ns""#)]);
    for value in [r#""18446744073709551616 ns""#, "18446744073710", "1e100"] {
        let error = refused(&[(field, value)]);
        assert_eq!(error.field(), field);
        assert_eq!(error.diagnostic().unwrap().unit, "ms");
    }
}

#[test]
fn quantities_out_of_range_report_value_unit_and_bounds() {
    let wide = format!("0x{}", "8".repeat(1000));
    for (path, value, diagnostic) in [
        (
            "hardware.frame_rate_hz",
            "0",
            r#"{"field":"hardware.frame_rate_hz","actual":0,"unit":"Hz","exclusive_minimum":0}"#,
        ),
        (
            "hardware.frame_rate_hz",
            "1e-310",
            r#"{"field":"hardware.frame_rate_hz","actual":1e-310,"unit":"Hz"}"#,
        ),
        (
            "camera.gain_db",
            "-2",
            r#"{"field":"camera.gain_db","actual":-2,"unit":"dB","minimum":0}"#,
        ),
        (
            "camera2.exposure_time_us",
            r#""-7 ns""#,
            r#"{"field":"camera2.exposure_time_us","actual":-0.007,"unit":"us","exclusive_minimum":0}"#,
        ),
        (
            "camera2.orientation_degrees",
            "100",
            r#"{"field":"camera2.orientation_degrees","actual":100,"unit":"deg","minimum":0,"maximum":270,"increment":90}"#,
        ),
        (
            "camera2.roi",
            "[0, 0, 12, 9223372036854775808]",
            r#"{"field":"camera2.roi","actual":9223372036854775808,"unit":"px","maximum":9223372036854775807}"#,
        ),
        (
            "recording.recording_capacity",
            "9223372036854775808",
            r#"{"field":"recording.recording_capacity","actual":9223372036854775808,"unit":"segments","maximum":9223372036854775807}"#,
        ),
        (
            "recording.recording_capacity",
            &wide,
            r#"{"field":"recording.recording_capacity","actual":null,"unit":"segments","maximum":9223372036854775807,"actual_bits":4000}"#,
        ),
        (
            "recording.writer_workers",
            "2",
            r#"{"field":"recording.writer_workers","actual":2,"unit":"workers","maximum":1}"#,
        ),
        (
            "recording.acknowledgement_pulse_ms",
            r#""0.99999999999999999 ms""#,
            r#"{"field":"recording.acknowledgement_pulse_ms","actual":"0.99999999999999999","unit":"ms","minimum":1}"#,
        ),
        (
            "recording.pre_trigger_frames",
            r#""-3 us""#,
            r#"{"field":"recording.pre_trigger_frames","actual":-3e-06,"unit":"s","minimum":0}"#,
        ),
        (
            "recording.pre_trigger_frames",
            "",
            r#"{"field":"recording.pre_trigger_frames","actual":null,"unit":"frames","minimum":0,"increment":1}"#,
        ),
        (
            "recording.post_trigger_frames",
            r#""3 ms""#,
            r#"{"field":"recording.post_trigger_frames","actual":0,"unit":"frames","minimum":1}"#,
        ),
        (
            "preview.frame_rate_hz",
            r#""24.5 fps""#,
            r#"{"field":"preview.frame_rate_hz","actual":24.5,"unit":"Hz","minimum":1,"maximum":30,"increment":1}"#,
        ),
    ] {
        let error = refused(&[(path, value)]);
        assert_eq!(error.diagnostic_json().as_deref(), Some(diagnostic));
        assert!(error.to_string().starts_with(path), "{error}");
    }

    // A single component of a region, and limits that span several keys
    for (path, value, field) in [
        ("camera.roi", "[0, -4, 12, 9]", "camera.roi.y"),
        ("camera2.roi", "[0, 0, 0, 9]", "camera2.roi.width"),
        ("recording.pre_trigger_frames", "99916", "recording.window"),
    ] {
        let error = refused(&[(path, value)]);
        assert_eq!(error.field(), field);
        assert!(error.diagnostic().is_some());
    }
    accepted(&[("recording.pre_trigger_frames", "99915")]);
}

#[test]
fn a_session_has_one_to_four_cameras_and_schema_2() {
    let single = TWO_CAMERAS.replace("[camera1]\nhardware_id = \"cam-left\"\n", "");
    for name in CameraName::ALL {
        let one = parse(&single.replace("[camera2]", &format!("[{name}]"))).unwrap();
        let cameras = &one.settings().cameras;
        assert_eq!(cameras.len(), 1);
        assert_eq!(cameras[&name].hardware_id, "cam-right");
    }
    let empty = single.replace("[camera2]\nhardware_id = \"cam-right\"\n", "");
    assert_eq!(
        parse(&empty).unwrap_err().diagnostic_json().as_deref(),
        Some(r#"{"field":"camera_count","actual":0,"unit":"cameras","minimum":1,"maximum":4}"#)
    );
    let session = accepted(&[
        ("camera3.hardware_id", r#""cam-3""#),
        ("camera4.hardware_id", r#""cam-4""#),
    ]);
    assert_eq!(session.settings().cameras.len(), 4);

    for version in ["1", "2.0", "true", "\"2\""] {
        let other = TWO_CAMERAS.replace(
            "schema_version = 2",
            &format!("later = 1\nschema_version = {version}"),
        );
        assert_eq!(parse(&other).unwrap_err().field(), "schema_version");
    }
    assert_eq!(parse("").unwrap_err().field(), "schema_version");
}

#[test]
fn malformed_documents_are_located() {
    for (content, place) in [
        (&b"a = 1\nb = [\n"[..], "line "),
        (b"a = 1\n\xffb = 2", "not UTF-8 text at byte 6"),
        (b"\xef\xbb\xbfschema_version = 2", "line 1, column 1"),
        (b"a = 1\n  a = 2", "line 2, column 3"),
    ] {
        let error = DeclaredSession::parse(content).unwrap_err();
        assert_eq!(error.field(), "configuration");
        assert!(error.to_string().starts_with(place), "{error}");
    }
}

#[test]
fn the_size_limit_counts_comments() {
    let mut text = TWO_CAMERAS.to_owned() + "#";
    text.extend(std::iter::repeat_n('x', MAX_DOCUMENT_BYTES - text.len()));
    assert!(parse(&text).is_ok());
    text.push('x');
    let error = parse(&text).unwrap_err();
    assert_eq!(
        error.diagnostic_json().as_deref(),
        Some(r#"{"field":"configuration","actual":4194305,"unit":"bytes","maximum":4194304}"#)
    );
}

#[test]
fn effective_toml_shares_what_most_cameras_have_in_common() {
    let session = requested(EVERY_KEY);
    let toml = session.effective_toml();
    let cameras = &toml[toml.find("[camera]").unwrap()..toml.find("[hardware]").unwrap()];
    assert_eq!(
        cameras,
        "\
[camera]
black_level = -12.0
exposure_time_us = 1750.0
gain_db = 3.5
gamma = 0.45
orientation_degrees = 90
pixel_format = \"Mono10\"
reverse_horizontal = true
reverse_vertical = false
roi = [64,8,1280,720]

[camera1]
hardware_id = \"cam-top\"

[camera3]
exposure_time_us = 1e-05
hardware_id = \"cam-side\"
reverse_horizontal = false
roi = [0,256,1280,512]

[camera4]
black_level = -0.0
gain_db = 0.0
gamma = 1e+16
hardware_id = \"cam-back\"
orientation_degrees = 270
reverse_vertical = true

"
    );
    assert_eq!(requested(toml), session);

    // Two cameras that differ have no majority.
    let tie = requested(&edited(&[("camera2.gain_db", "2")]));
    assert_eq!(tie.effective_toml().matches("gain_db").count(), 2);
}

fn readback() -> Readback {
    let camera = |x, exposure_time_us| CameraReadback {
        pixel_format: PixelFormat::Mono12,
        settings: CameraSettings {
            readout_region: ReadoutRegion::new(x, 32, 800, 600).unwrap(),
            exposure_time_us,
            gain_db: 0.1,
            black_level: 1.0,
            gamma: 1.0,
            reverse_horizontal: false,
            reverse_vertical: true,
        },
    };
    Readback {
        frame_rate_hz: 124.875,
        pulse_width_us: 11.75,
        cameras: BTreeMap::from([
            ("cam-left".to_owned(), camera(17, 1001.5)),
            ("cam-right".to_owned(), camera(23, 998.25)),
        ]),
    }
}

#[test]
fn an_applied_session_holds_the_values_read_back() {
    let requested = requested(TWO_CAMERAS);
    let applied: AppliedSession = requested.applied(&readback()).unwrap();
    let settings = applied.settings();
    assert_eq!(settings.hardware.frame_rate_hz, 124.875);
    assert_eq!(settings.pixel_format, PixelFormat::Mono12);
    let right = &settings.cameras[&CameraName::Camera2];
    assert_eq!(right.hardware_id, "cam-right");
    assert_eq!(right.settings, readback().cameras["cam-right"].settings);
    // The window is not computed again from the applied rate.
    assert_eq!(
        settings.recording.window,
        requested.settings().recording.window
    );
    assert_ne!(applied.sha256(), requested.sha256());
    assert_eq!(
        parse(applied.effective_toml()).unwrap().settings(),
        settings
    );
}

#[test]
fn an_unusable_readback_gives_no_applied_session() {
    let session = requested(&edited(&[("recording.filename", r#""<width>""#)]));
    session.applied(&readback()).unwrap();

    let mut other = readback();
    let camera = other.cameras.remove("cam-right").unwrap();
    other.cameras.insert("cam-other".to_owned(), camera);
    assert!(matches!(
        session.applied(&other),
        Err(ReadbackError::OtherCameras { .. })
    ));

    let mut mixed = readback();
    mixed.cameras.get_mut("cam-left").unwrap().pixel_format = PixelFormat::Mono8;
    assert!(matches!(
        session.applied(&mixed),
        Err(ReadbackError::MixedPixelFormats(_))
    ));

    let mut unusable = readback();
    let right = unusable.cameras.get_mut("cam-right").unwrap();
    right.settings.gain_db = f64::NAN;
    let Err(ReadbackError::Setting(error)) = session.applied(&unusable) else {
        panic!("a gain that is not a number was accepted");
    };
    assert_eq!(error.field(), "camera2.gain_db");
    // Its message is part of that of the outer error.
    let outer = ReadbackError::Setting(error);
    assert!(std::error::Error::source(&outer).is_none());

    // The name of the recordings needs one width.
    let mut narrower = readback();
    let left = narrower.cameras.get_mut("cam-left").unwrap();
    left.settings.readout_region = ReadoutRegion::new(17, 32, 799, 600).unwrap();
    let Err(ReadbackError::Setting(error)) = session.applied(&narrower) else {
        panic!("an ambiguous file name was accepted");
    };
    assert_eq!(error.field(), "recording.filename");
}

#[test]
fn exposures_and_pulse_end_before_the_next_trigger() {
    let timing = |edits: &[(&str, &str)]| accepted(edits).settings().timing_errors();
    // The period at 125 Hz is 8 ms.
    assert_eq!(timing(&[("camera2.exposure_time_us", "7999.9")]), []);
    let errors = timing(&[("camera2.exposure_time_us", r#""8 ms""#)]);
    assert_eq!(errors.len(), 1);
    assert_eq!(
        errors[0].diagnostic_json().as_deref(),
        Some(
            r#"{"field":"camera2.exposure_time_us","actual":8000.0,"unit":"us","exclusive_maximum":8000.0}"#
        )
    );
    let errors = timing(&[
        ("camera2.exposure_time_us", "8001"),
        ("hardware.pulse_width_us", "9000"),
    ]);
    let fields: Vec<_> = errors.iter().map(|error| error.field()).collect();
    assert_eq!(
        fields,
        ["camera2.exposure_time_us", "hardware.pulse_width_us"]
    );

    // An inherited exposure is named after each camera that uses it.
    let session = accepted(&[
        ("camera.exposure_time_us", "8500"),
        ("camera1.exposure_time_us", "2000"),
    ]);
    let errors = session.settings().timing_errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].field(), "camera2.exposure_time_us");
}

/// Earlier releases accept such a value and store its hash. Only settings that
/// are integers themselves are limited to 64 bits.
#[test]
fn a_float_setting_may_be_written_as_an_integer_beyond_64_bits() {
    let session = requested(&edited(&[(
        "camera1.black_level",
        "1180591620717411303425",
    )]));
    let json = session.canonical_json();
    assert!(
        json.contains(r#""black_level":1.1805916207174113e+21"#),
        "{json}"
    );
}

/// A TOML string that spells every character as an escape.
fn quoted(text: &str) -> String {
    let escapes: String = text
        .chars()
        .map(|character| format!("\\U{:08X}", character as u32))
        .collect();
    format!("\"{escapes}\"")
}

fn positive() -> impl Strategy<Value = f64> {
    prop_oneof![
        0.001..100_000.0_f64,
        proptest::num::f64::POSITIVE.prop_filter("finite", |value| value.is_finite()),
    ]
}

/// Values that several cameras are likely to share.
fn camera() -> impl Strategy<Value = String> {
    (
        prop_oneof![Just(0.5), positive()],
        prop_oneof![Just(-0.0), Just(0.0), proptest::num::f64::NORMAL],
        prop_oneof![Just([1, 2, 3, 4]), prop::array::uniform4(1..i64::MAX)],
        any::<bool>(),
        0..2,
    )
        .prop_map(|(exposure, black_level, roi, reverse, quarter_turns)| {
            format!(
                "exposure_time_us = {exposure:e}\nblack_level = {black_level:e}\nroi = {roi:?}\n\
                 reverse_vertical = {reverse}\norientation_degrees = {}\n",
                quarter_turns * 90
            )
        })
}

prop_compose! {
    fn session_file()(
        rate in 1.0..10_000.0_f64,
        cameras in prop::collection::vec(camera(), 1..=4),
        serial in any::<String>().prop_filter("not empty", |text| !text.is_empty()),
        directory in "(/[^/\u{0}]{1,4}){1,3}".prop_filter("normal form", |path| {
            !path.split('/').any(|part| matches!(part, "." | ".."))
        }),
        gain in positive(),
    ) -> String {
        let mut text = format!(
            "schema_version = 2\n[hardware]\nboard_serial = {}\nframe_rate_hz = {rate:?}\n\
             pulse_width_us = 4\n[camera]\ngain_db = {gain:e}\n",
            quoted(&serial)
        );
        for (index, camera) in cameras.iter().enumerate() {
            let number = index + 1;
            let id = quoted(&format!("{serial}{number}"));
            text += &format!("[camera{number}]\nhardware_id = {id}\n{camera}");
        }
        text + &format!(
            "[recording]\ndirectory = {}\npre_trigger_frames = 5\npost_trigger_frames = 6\n",
            quoted(&directory)
        )
    }
}

proptest! {
    #[test]
    fn effective_toml_reads_back_as_the_same_session(text in session_file()) {
        let session = requested(&text);
        let again = requested(session.effective_toml());
        prop_assert_eq!(again.canonical_json(), session.canonical_json());
        prop_assert_eq!(again.sha256(), session.sha256());
        prop_assert_eq!(again.effective_toml(), session.effective_toml());
    }

    /// What loads can name every recording of the session.
    #[test]
    fn accepted_templates_name_every_recording(
        template in "(com|LPT|h|\\.h|\\.|5|[1-9]| |a|<recording>|<recording:[1-3]>|<run>|<unix>|<day>|<cameras>){1,5}",
        recording in prop_oneof![1..200_u64, any::<u64>()],
        seconds in 1_000_000_000..5_000_000_000_u64,
        run in any::<[u8; 16]>(),
    ) {
        let edits = [("recording.filename", format!("\"{template}\""))];
        let Ok(session) = parse(&edited(&edits.each_ref().map(|(k, v)| (*k, v.as_str())))) else {
            return Ok(());
        };
        let session = session.with_directory(Path::new("/r")).unwrap();
        let recording = NonZeroU64::new(recording).unwrap_or(NonZeroU64::MIN);
        let at = UNIX_EPOCH + Duration::from_secs(seconds);
        let stem = session.recording_stem(at, recording, RunId::from_bytes(run));
        prop_assert!(stem.is_ok(), "{template} {recording}: {stem:?}");
    }

    #[test]
    fn arbitrary_values_never_panic(
        key in prop::sample::select(vec![
            "hardware.frame_rate_hz", "camera.exposure_time_us", "camera2.roi",
            "camera1.orientation_degrees", "recording.pre_trigger_frames",
            "recording.filename", "recording.keyboard_binding", "preview.worker_memory_mib",
        ]),
        value in r#"-?[0-9]{1,30}(\.[0-9]{1,30})?(e-?[0-9]{1,20})?|"[0-9.+-]{0,9} ?(ms|frames|GiB|Hz)"|"[^"\\]{0,9}"|\[(-?[0-9]{1,25},?){0,5}\]"#,
    ) {
        if let Err(error) = parse(&edited(&[(key, &value)])) {
            prop_assert!(!error.field().is_empty());
        }
    }
}

#[test]
fn a_recording_directory_is_absolute_and_has_one_spelling() {
    for directory in [
        "recordings",
        "../x",
        "/a\0b",
        "/a/",
        "/a/.",
        "/a/./b",
        "/a/b/..",
        "/a//b",
        "//a",
        "",
        "C:/a",
        r"C:\a",
    ] {
        let error = parse(TWO_CAMERAS)
            .unwrap()
            .with_directory(Path::new(directory))
            .unwrap_err();
        assert_eq!(error.field(), "recording.directory");
    }
    // Also where these are no absolute paths.
    for directory in ["/", "/a", "/a b/..c/d."] {
        let session = parse(TWO_CAMERAS).unwrap();
        let session = session.with_directory(Path::new(directory)).unwrap();
        assert_eq!(session.directory(), Path::new(directory));
    }
}
