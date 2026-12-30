//! The program against a frame grabber without hardware.

mod layout;
mod neutral;
mod survey;

use std::{
    collections::BTreeMap,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

use basler_framegrabber::{
    Count, Counter, Error, Fault, Frame, Operation, OutputState, Value,
    parameter::{self as p, FrontOutput, Reading, TriggerState},
};
use cam_recorder_camera_process::{
    CameraDriver, Cameras, CapturedImage, OpenFailure, SHORT_RUN_LIMIT,
};
use cam_recorder_camera_protocol::{
    BoardConnection, CameraCounters, CameraError, CameraState, CounterReading, CurrentSettings,
    Fact, ImageStatus, OpenRequest, Opened, PciLink, ReleaseReport, RequestedCamera, SettingRange,
    SettingRanges, TriggerRouting,
};
use cam_recorder_config::{CameraSettings, Hardware};
use cam_recorder_model::{
    CameraName::{self, *},
    PixelFormat, ReadoutRegion,
};

use crate::{
    cameras::RealCameras,
    driver::Driver,
    fake::{Fake, PCIE_3_X8, State, Trouble, fault},
    gpio_bank::GpioBank,
};

/// On channels 0 and 1. The serial number that comes first as a text triggers all.
const SERIALS: [&str; 2] = ["9002", "10001"];

fn request() -> OpenRequest {
    let camera = |serial: &str, region: [u64; 4], step: f64| RequestedCamera {
        hardware_id: serial.to_owned(),
        settings: CameraSettings {
            readout_region: ReadoutRegion::new(region[0], region[1], region[2], region[3]).unwrap(),
            exposure_time_us: 1500.0 + step,
            gain_db: 1.5 + step,
            black_level: 2.0 + step,
            gamma: 1.0 + step,
            reverse_horizontal: step == 0.0,
            reverse_vertical: step != 0.0,
        },
    };
    OpenRequest {
        hardware: Hardware {
            board_serial: "imaWorx SN_00AB12".to_owned(),
            frame_rate_hz: 210.0,
            pulse_width_us: 100.0,
            frame_trigger_output_enabled: true,
        },
        pixel_format: PixelFormat::Mono12,
        cameras: [
            (Camera1, camera(SERIALS[0], [16, 32, 1024, 768], 0.0)),
            (Camera2, camera(SERIALS[1], [48, 64, 1280, 512], 0.25)),
        ]
        .into(),
        front_gpio_board_index: 0,
    }
}

type Opening = Result<(RealCameras<Fake>, Opened), OpenFailure>;

fn open(fake: &Fake) -> Opening {
    Driver::new(fake.clone()).open(&request())
}

fn cameras(fake: &Fake) -> RealCameras<Fake> {
    open(fake)
        .unwrap_or_else(|failure| panic!("{}", failure.error))
        .0
}

fn error(opening: Opening) -> OpenFailure {
    match opening {
        Ok(_) => panic!("it was opened"),
        Err(failure) => failure,
    }
}

#[test]
fn every_setting_is_written_in_the_order_that_the_camera_needs() {
    let fake = Fake::new(&SERIALS);
    fake.put(1, p::TRIGGER_ACTIVATION, "AnyEdge".to_owned());
    let (_cameras, opened) = open(&fake).unwrap_or_else(|failure| panic!("{}", failure.error));
    let calls = fake.state().calls.clone();
    assert_eq!(
        calls[1],
        r#"open parallel Some("00ab12") ["9002", "10001"]"#
    );
    let writes = |channel: u32| {
        let start = format!("write {channel} ");
        let writes = calls.iter().filter_map(|call| call.strip_prefix(&start));
        writes.map(str::to_owned).collect::<Vec<_>>()
    };
    assert_eq!(
        writes(1),
        [
            "TriggerState SyncStop",
            "TriggerSelector FrameStart",
            "TriggerMode Off",
            "ExposureMode Timed",
            "ReverseX false",
            "ReverseY true",
            "OffsetX 0",
            "OffsetY 0",
            "Width 1280",
            "Height 512",
            "OffsetX 48",
            "OffsetY 64",
            "PixelFormat Mono12",
            "ExposureAuto Off",
            "GainAuto Off",
            "ExposureTime 1500.25",
            "Gain 1.75",
            "BlackLevel 2.25",
            "Gamma 1.25",
            "TestPattern Off",
            "TriggerSource CxpTrigger0",
            "AcquisitionFrameRateEnable false",
            "TriggerActivation RisingEdge",
            "TriggerMode On",
            "TriggerState SyncStop",
            "AreaTriggerMode Generator",
            "TriggerOutputFrequency 210",
            "TriggerPulseFormGenerator0Width 100",
            // Both listen to the generator of the camera whose serial number is the
            // first one as a text.
            "CxpLinkTrigger0Source CamBPulseGenerator0RisingEdge",
            "TriggerOutStatisticsSource PulseGenerator0",
            "OverflowEventSelect IncompleteLost",
        ]
    );
    let of_first = writes(0);
    // This camera has no such setting at the moment.
    assert!(!of_first.iter().any(|write| write.contains("Activation")));
    assert!(of_first.contains(&"CxpLinkTrigger0Source CamBPulseGenerator0RisingEdge".to_owned()));
    let output = "TriggerOutSelectFrontGPO0 CamBPulseGenerator0";
    assert_eq!(of_first.last().unwrap(), output);

    assert_eq!(opened.generator, Camera2);
    assert_eq!(opened.board.serial, "00ab12");
    assert_eq!(opened.warnings, [""; 0]);
    let wanted = request();
    assert_eq!(opened.applied.frame_rate_hz, 210.0);
    for (name, serial, connector) in [(Camera1, "9002", 4), (Camera2, "10001", 3)] {
        let applied = &opened.applied.cameras[serial];
        assert_eq!(applied.settings, wanted.cameras[&name].settings);
        assert_eq!(applied.pixel_format, PixelFormat::Mono12);
        let facts = &opened.cameras[&name];
        assert_eq!(facts.serial, serial);
        assert_eq!(facts.connector, connector);
        assert_eq!(facts.channel, 4 - connector);
        assert_eq!(facts.sensor_readout_us, 4_700.0);
        assert_eq!(facts.highest_acquisition_rate_hz, 260.0);
        assert_eq!(facts.highest_transfer_rate_hz, 240.0);
        assert_eq!(facts.link, Ok(format!("CXP12_X{}", 5 - connector)));
    }
}

#[test]
fn the_frame_trigger_leaves_the_board_only_if_it_is_wanted() {
    let fake = Fake::new(&SERIALS);
    let mut request = request();
    request.hardware.frame_trigger_output_enabled = false;
    let opened = Driver::new(fake.clone()).open(&request);
    assert!(opened.is_ok());
    let output = fake.get(0, p::FRONT_OUTPUT_0);
    assert_eq!(output, Some(Reading::Known(FrontOutput::Ground)));
}

/// Whichever call fails or shows another value: nothing stays on, and the error says
/// what it was.
#[test]
fn trouble_with_any_call_ends_the_opening_with_safe_outputs() {
    let fresh = || {
        let fake = Fake::new(&SERIALS);
        for channel in 0..2 {
            fake.put(channel, p::TRIGGER_ACTIVATION, "AnyEdge".to_owned());
        }
        fake
    };
    let fake = fresh();
    assert!(open(&fake).is_ok());
    let calls = fake.state().calls.clone();
    let mut accepted = BTreeMap::<_, Vec<String>>::new();
    for (number, call) in calls.iter().enumerate() {
        if call.starts_with("open") {
            continue;
        }
        for trouble in [Trouble::Error, Trouble::OtherValue] {
            let fake = fresh();
            fake.state().trouble = Some((number, trouble));
            let failure = match open(&fake) {
                Ok(_) => {
                    accepted
                        .entry(format!("{trouble:?}"))
                        .or_default()
                        .push(call.clone());
                    continue;
                }
                Err(failure) => failure,
            };
            assert!(fake.is_given_back(), "{trouble:?} at {number}, {call}");
            let released = failure.released.unwrap();
            // Without this answer nobody knows what ground means.
            let is_known = !call.starts_with("front GPIO bank");
            assert_eq!(released.outputs_are_safe(), is_known, "{call}");
            assert!(released.released.is_ok());
            let words: Vec<_> = call.split(' ').collect();
            let ["read" | "write", channel, parameter, ..] = words[..] else {
                continue;
            };
            let text = failure.error.to_string();
            let front = parameter.contains("Front");
            let owner = match channel {
                "0" if !front => "camera1",
                "1" => "camera2",
                _ => "",
            };
            // The reference input is explained instead of named.
            let words = text.to_lowercase().replace(' ', "");
            let named = words.contains(&parameter.to_lowercase()) || parameter == "FrontGPI";
            assert!(named && text.contains(owner), "{call}: {text}");
        }
    }
    // A failed initial layout probe means the full layout is written.
    // These cameras lack ReverseX until the first write.
    let layout = ["read 0 ReverseX", "read 1 ReverseX"];
    // A camera without these settings does not need them.
    let probe = ["read 0 TriggerActivation", "read 1 TriggerActivation"];
    let link = [
        "read 0 CxpLinkConfigurationStatus",
        "read 1 CxpLinkConfigurationStatus",
    ];
    assert_eq!(accepted["Error"], [layout, probe, link].concat());
    // The rest is read after the last check, only to report it.
    let reported = &accepted["OtherValue"];
    let last_check = calls.iter().rposition(|call| call.contains("FrontGPO0"));
    let after: Vec<_> = calls[last_check.unwrap() + 1..]
        .iter()
        .filter(|call| call.starts_with("read"))
        .collect();
    let (probes, reports): (Vec<_>, Vec<_>) = reported
        .iter()
        .partition(|call| call.contains("TriggerActivation") || call.contains("ReverseX"));
    // An optional trigger setting is probed again in the final check.
    assert_eq!(
        probes,
        [layout[0], probe[0], layout[1], probe[1], probe[0], probe[1]]
    );
    assert!(
        reports.iter().all(|call| after.contains(call)),
        "{reports:?}"
    );
}

/// The recording would describe itself with values that nobody has compared.
#[test]
fn a_last_reading_of_a_setting_that_differs_is_refused() {
    let probe = Fake::new(&SERIALS);
    assert!(open(&probe).is_ok());
    let calls = probe.state().calls.clone();
    for setting in [
        "0 OffsetX",
        "1 Width",
        "0 PixelFormat",
        "1 ExposureTime",
        "0 Gain",
        "1 BlackLevel",
        "0 Gamma",
        "1 ReverseY",
        "1 TriggerOutputFrequency",
        "1 TriggerPulseFormGenerator0Width",
    ] {
        let read = format!("read {setting}");
        let last = calls.iter().rposition(|call| *call == read).unwrap();
        let fake = Fake::new(&SERIALS);
        fake.state().trouble = Some((last, Trouble::OtherValue));
        let failure = error(open(&fake));
        assert!(
            matches!(failure.error, CameraError::SettingDiffers { .. }),
            "{setting}: {}",
            failure.error
        );
    }
}

#[test]
fn hardware_that_cannot_do_the_recording_is_refused() {
    let check = |change: &dyn Fn(&Fake), expected: &str| {
        let fake = Fake::new(&SERIALS);
        change(&fake);
        let text = error(open(&fake)).error.to_string();
        assert!(text.contains(expected), "{text}");
        assert!(fake.is_given_back());
    };
    check(
        &|fake| fake.state().clock_hz = 125_000_000,
        "camera1 counts 125000000 ticks per second, expected 1000000000",
    );
    check(
        &|fake| {
            fake.state().bank = GpioBank {
                outputs: "in",
                ..GpioBank::REQUIRED
            }
        },
        "must be configured se,pu,ni; persistent gpioTool settings are se,pu,in",
    );
    check(
        &|fake| fake.put(0, p::FRONT_INPUTS, 0b1101),
        "Front GPI1 known-high reference is low",
    );
    check(
        &|fake| fake.state().cameras[1].model = "Another".to_owned(),
        "unsupported camera model Another of camera2, expected a2A2448-210cm, connect such a camera",
    );
    check(
        &|fake| {
            fake.state().cameras.pop();
        },
        "missing required cameras 10001",
    );
    check(
        &|fake| fake.put(1, p::RESULTING_ACQUISITION_FRAME_RATE, 209.99),
        "camera2 cannot deliver 210 Hz: it reports at most 209.99 Hz",
    );
    check(
        &|fake| fake.put(0, p::RESULTING_TRANSFER_FRAME_RATE, 105.0),
        "camera1 cannot deliver 210 Hz: it reports at most 105.00 Hz",
    );
    check(
        &|fake| fake.put(1, p::RESULTING_TRANSFER_FRAME_RATE, f64::NAN),
        "camera2 reports the unusable BslResultingTransferFrameRate NaN",
    );
    for highest in [Some(PCIE_3_X8), None] {
        check(
            &|fake| {
                fake.state().connection = Some(BoardConnection {
                    current: PciLink {
                        gigatransfers_per_s: 2.5,
                        lanes: 1,
                    },
                    highest,
                });
            },
            "over PCIe 2.5 GT/s x1",
        );
    }
}

#[test]
fn a_slow_first_camera_does_not_hide_the_slower_one_or_the_board() {
    let fake = Fake::new(&SERIALS);
    fake.put(0, p::RESULTING_TRANSFER_FRAME_RATE, 200.0);
    fake.put(1, p::RESULTING_ACQUISITION_FRAME_RATE, 110.0);
    let failure = error(open(&fake));
    assert!(failure.error.to_string().contains("camera1 cannot deliver"));
    let measured = failure.readback.unwrap();
    assert_eq!(measured.cameras[&Camera1].highest_transfer_rate_hz, 200.0);
    assert_eq!(
        measured.cameras[&Camera2].highest_acquisition_rate_hz,
        110.0
    );
    assert_eq!(measured.cameras[&Camera2].serial, SERIALS[1]);
    assert_eq!(
        measured.applied.cameras[SERIALS[1]]
            .settings
            .exposure_time_us,
        1500.25
    );
    // Two bytes per Mono12 pixel on the board, for both actual shapes.
    let bytes = 2.0 * (1024.0 * 768.0 + 1280.0 * 512.0);
    assert!((measured.board_hz.unwrap() - 6520e6 / bytes).abs() < 1e-8);
    assert!(failure.released.unwrap().outputs_are_safe());
    assert!(fake.is_given_back());
}

#[test]
fn a_slow_board_reports_its_own_limit_and_the_measured_camera_speeds() {
    let fake = Fake::new(&SERIALS);
    fake.state().connection = Some(BoardConnection {
        current: PciLink {
            gigatransfers_per_s: 2.5,
            lanes: 1,
        },
        highest: Some(PCIE_3_X8),
    });
    let failure = error(open(&fake));
    assert!(failure.error.to_string().contains("over PCIe"));
    let measured = failure.readback.unwrap();
    assert_eq!(measured.cameras.len(), 2);
    assert!(measured.board_hz.unwrap() < 210.0);
    assert!(failure.released.unwrap().outputs_are_safe());
    assert!(fake.is_given_back());
}

#[test]
fn a_pulse_that_fills_the_time_between_two_frames_is_refused_before_the_board_is_opened() {
    // The period at 210 Hz is 4761.9 us.
    for (width, is_refused) in [(4761.0, false), (5000.0, true)] {
        let fake = Fake::new(&SERIALS);
        let mut request = request();
        request.hardware.pulse_width_us = width;
        let opening = Driver::new(fake.clone()).open(&request);
        assert_eq!(opening.is_err(), is_refused, "{width}");
        if is_refused {
            let failure = error(opening);
            assert_eq!(
                failure.error.to_string(),
                "hardware.pulse_width_us of 5000 must be shorter than the time between two \
                 frames, which is 4761.9 us at 210 Hz"
            );
            assert!(failure.readback.is_none());
            assert!(failure.released.is_none() && fake.state().calls.is_empty());
        }
    }
}

#[test]
fn a_pulse_that_the_board_rounds_to_the_time_between_two_frames_is_refused() {
    for (width, is_refused) in [(4999.9968, false), (4999.999, true)] {
        let fake = Fake::new(&SERIALS);
        fake.state().pulse_width_step_us = Some(0.0032);
        let mut request = request();
        request.hardware.frame_rate_hz = 200.0;
        request.hardware.pulse_width_us = width;
        let opening = Driver::new(fake.clone()).open(&request);
        assert_eq!(opening.is_err(), is_refused, "{width}");
        if is_refused {
            let failure = error(opening);
            let text = failure.error.to_string();
            assert!(text.contains("5000.0 us at 200 Hz"), "{text}");
            let measured = failure.readback.unwrap();
            assert_eq!(measured.applied.pulse_width_us, 5000.0);
            assert!(measured.cameras.is_empty());
            assert!(failure.released.unwrap().outputs_are_safe());
            assert!(fake.is_given_back());
        }
    }
}

#[test]
fn a_slow_or_unknown_connection_that_may_suffice_is_a_warning() {
    for (connection, expected) in [
        (
            Some(BoardConnection {
                current: PciLink {
                    lanes: 4,
                    ..PCIE_3_X8
                },
                highest: Some(PCIE_3_X8),
            }),
            "connected with PCIe 8 GT/s x4, but supports 8 GT/s x8",
        ),
        (
            Some(BoardConnection {
                current: PCIE_3_X8,
                highest: None,
            }),
            "maximum link speed or lane count is unknown",
        ),
        (None, "a synthetic reason"),
    ] {
        let fake = Fake::new(&SERIALS);
        fake.state().connection = connection;
        let (_, opened) = open(&fake).unwrap_or_else(|failure| panic!("{}", failure.error));
        assert_eq!(opened.warnings.len(), 1);
        if connection.is_none() {
            let warning = &opened.warnings[0];
            assert!(
                warning.contains("slot speed") && warning.contains("lane count"),
                "{warning}"
            );
        }
        assert!(
            opened.warnings[0].contains(expected),
            "{:?}",
            opened.warnings
        );
    }
}

#[test]
fn a_camera_link_that_is_slower_than_it_could_be_is_a_warning() {
    let fake = Fake::new(&SERIALS);
    fake.put(1, p::LINK_CONFIGURATION_STATUS, "CXP6_X1".to_owned());
    let (_, opened) = open(&fake).unwrap_or_else(|failure| panic!("{}", failure.error));
    let [warning] = &opened.warnings[..] else {
        panic!("{:?}", opened.warnings);
    };
    assert!(
        warning.starts_with("camera2 is connected with CXP6_X1"),
        "{warning}"
    );
}

#[test]
fn a_board_that_was_not_opened_reports_what_is_known_of_its_outputs() {
    let cause = Error::MissingCameras {
        missing: vec!["10001".to_owned()],
        found: vec!["9002".to_owned()],
    };
    let missing = CameraError::CamerasMissing {
        missing: vec!["10001".to_owned()],
    };
    let with_cleanup = Error::Cleanup {
        cause: Some(Box::new(cause.clone())),
        failures: vec![Error::Driver {
            channel: None,
            fault: fault("still open"),
        }],
    };
    for (library, outputs, safe, given_back) in [
        (cause.clone(), OutputState::Untouched, None, true),
        (cause.clone(), OutputState::Grounded, Some(true), true),
        (cause, OutputState::Unknown, Some(false), true),
        (with_cleanup, OutputState::Grounded, Some(true), false),
    ] {
        let fake = Fake::new(&SERIALS);
        fake.state().open_error = Some((library, outputs));
        let failure = error(open(&fake));
        assert_eq!(failure.error, missing);
        let released = failure.released;
        assert_eq!(
            released.as_ref().map(|report| report.outputs_are_safe()),
            safe
        );
        if let Some(report) = released {
            let text = report.released.err().map(|error| error.to_string());
            assert_eq!(text.is_none(), given_back);
            assert!(text.is_none_or(|text| text.contains("still open")));
        }
    }
}

#[test]
fn both_connection_errors_survive_a_long_vendor_message_and_a_cleanup_failure() {
    let connect = |reason| Fault {
        operation: Operation::ConnectCamera,
        ..fault(reason)
    };
    let cause = Error::CameraConnections {
        failures: [
            (1, connect(&format!("first {}", "€".repeat(1000)))),
            (0, connect("second")),
        ],
    };
    let cleanup = Error::Cleanup {
        cause: Some(Box::new(cause)),
        failures: vec![Error::Driver {
            channel: None,
            fault: fault("still open"),
        }],
    };
    let fake = Fake::new(&SERIALS);
    fake.state().open_error = Some((cleanup, OutputState::Grounded));
    let failure = error(open(&fake));
    let CameraError::Failed(text) = failure.error else {
        panic!("expected a camera connection failure");
    };
    let (one, two) = text.split_once("DMA channel 0").unwrap();
    assert!(
        one.contains("DMA channel 1") && one.contains("first"),
        "{text}"
    );
    assert!(
        two.contains("second") && text.contains("cables of all cameras"),
        "{text}"
    );
    let report = failure.released.unwrap();
    assert!(report.outputs_are_safe());
    assert!(
        report
            .released
            .unwrap_err()
            .to_string()
            .contains("still open")
    );
}

/// Two cameras whose channels and connectors are not in the same order.
fn installed() -> Fake {
    let fake = Fake::new(&["31", "32"]);
    for (camera, (port, dma)) in fake.state().cameras.iter_mut().zip([(3, 0), (1, 2)]) {
        (camera.port, camera.dma) = (port, dma);
    }
    set_up_cameras(&fake, &[0, 2]);
    fake
}

fn set_up_cameras(fake: &Fake, channels: &[u32]) {
    for &channel in channels {
        let base = f64::from(channel) * 250.0;
        fake.put(channel, p::SENSOR_WIDTH, 2448);
        fake.put(channel, p::SENSOR_HEIGHT, 2048);
        fake.put(channel, p::WIDTH_MAX, 2448);
        fake.put(channel, p::HEIGHT_MAX, 2048);
        // The limits that a region of 1024 x 768 leaves.
        fake.put(channel, p::OFFSET_X, 16);
        fake.put(channel, p::OFFSET_Y, 32);
        fake.put(channel, p::WIDTH, 1024);
        fake.put(channel, p::HEIGHT, 768);
        fake.put(channel, p::REVERSE_X, false);
        fake.put(channel, p::REVERSE_Y, true);
        fake.put(channel, p::PIXEL_FORMAT, p::PixelFormat::Mono10);
        fake.put_range(channel, p::OFFSET_X, (0, 1424, Some(4)));
        fake.put_range(channel, p::OFFSET_Y, (0, 1280, Some(2)));
        fake.put_range(channel, p::WIDTH, (8, 2432, Some(4)));
        fake.put_range(channel, p::HEIGHT, (6, 2016, Some(2)));
        for (index, parameter) in [
            p::EXPOSURE_TIME,
            p::GAIN,
            p::BLACK_LEVEL,
            p::GAMMA,
            p::TRIGGER_OUTPUT_FREQUENCY,
            p::PULSE_GENERATOR_WIDTH,
        ]
        .into_iter()
        .enumerate()
        {
            let lowest = base + 10.0 * index as f64;
            fake.put(channel, parameter, lowest + 1.0);
            fake.put_range(channel, parameter, (lowest, lowest + 5.0, None));
        }
        fake.put(channel, p::AREA_TRIGGER_MODE, p::AreaTriggerMode::Generator);
        // What a real board has after it was opened.
        fake.put_unlisted(channel, p::LINK_TRIGGER_SOURCE, 0);
    }
}

#[test]
fn a_search_overlaps_channel_reads_and_returns_cameras_in_port_order() {
    let fake = Fake::new(&SERIALS);
    set_up_cameras(&fake, &[0, 1]);
    let reads = Mutex::new([0; 2]);
    let changed = Condvar::new();
    let now = |channel: u32| {
        // The third clock check follows the first SDK read. Hold both
        // readers there until each has read its own link status.
        let mut calls = reads.lock().unwrap();
        calls[channel as usize] += 1;
        if calls[channel as usize] == 3 {
            changed.notify_all();
            let (calls, _) = changed
                .wait_timeout_while(calls, Duration::from_secs(3), |calls| {
                    calls.iter().any(|count| *count < 3)
                })
                .unwrap();
            assert!(calls.iter().all(|count| *count >= 3));
        }
        Instant::now()
    };
    let found = crate::discovery::inventory_at(&fake, None, now);
    let channels: Vec<_> = found.cameras.iter().map(|camera| camera.channel).collect();
    assert_eq!(channels, [1, 0]);
    assert_eq!(found.cameras[0].link.as_deref(), Ok("CXP12_X2"));
    assert_eq!(found.cameras[1].link.as_deref(), Ok("CXP12_X1"));
}

#[test]
fn a_search_leaves_time_for_the_other_three_cameras() {
    let fake = Fake::new(&["a", "b", "c", "d"]);
    set_up_cameras(&fake, &[0, 1, 2, 3]);
    for channel in 0..4 {
        fake.state().xml.insert(channel, description(&["Mono10"]));
        fake.put(channel, p::TRIGGER_STATE, TriggerState::SyncStop);
    }
    let start = Instant::now();
    let search = |delay| {
        fake.state().calls.clear();
        // A slow read advances only that camera's clock. Other channels
        // must see the same budget regardless of how the workers interleave.
        let now = |channel: u32| {
            let number = channel.to_string();
            let calls = fake
                .state()
                .calls
                .iter()
                .filter(|call| call.split_whitespace().nth(1) == Some(number.as_str()))
                .count();
            let cost = if channel == 3 {
                delay
            } else {
                Duration::from_millis(5)
            };
            start + cost * calls as u32
        };
        let found = crate::discovery::inventory_at(&fake, None, now);
        let total: Duration = (0..4).map(|channel| now(channel) - start).sum();
        assert!(total < SHORT_RUN_LIMIT / 2, "{total:?}");
        found.cameras
    };
    let healthy = search(Duration::from_millis(5));
    // Even successful reads must stop when they take too long together.
    let slow = search(Duration::from_millis(250));
    assert_eq!(slow[1..], healthy[1..]);
    let state = slow[0].state.as_ref().unwrap();
    assert_eq!(state.settings.width, Ok(1024));
    let reason = state
        .trigger
        .pulse_width_us
        .as_ref()
        .unwrap_err()
        .to_string();
    assert!(reason.contains("too slowly"), "{reason}");

    fake.state().unreadable = [
        p::LINK_CONFIGURATION_STATUS.name(),
        p::OFFSET_X.name(),
        p::OFFSET_Y.name(),
        p::WIDTH.name(),
    ]
    .map(|name| (3, name))
    .to_vec();
    for delay in [Duration::from_secs(1), Duration::ZERO] {
        let dead = search(delay);
        assert_eq!(dead[1..], healthy[1..]);
        let state = dead[0].state.as_ref().unwrap();
        let reason = state.settings.height.as_ref().unwrap_err().to_string();
        let cause = if delay.is_zero() {
            "first three"
        } else {
            "too slowly"
        };
        assert!(
            reason.contains("not read") && reason.contains(cause),
            "{reason}"
        );
        assert!(state.pixel_formats.is_err() && state.ranges.gamma.is_err());
    }
}

#[test]
fn identity_scan_skips_settings_but_grounds_and_checks_both_outputs() {
    let fake = installed();
    let discovery = Driver::new(fake.clone()).identities();
    let report = discovery.released.unwrap();
    assert!(report.outputs_are_safe() && report.released.is_ok());
    assert!(fake.is_given_back());
    assert_eq!(
        fake.state().calls,
        [
            "scan",
            "write 0 TriggerOutSelectFrontGPO0 GND",
            "write 0 TriggerOutSelectFrontGPO1 GND",
            "close 0",
            "front GPIO bank 0",
        ]
    );
    let inventory = discovery.found.unwrap();
    assert!(inventory.front_reference_high.is_err());
    let cameras = inventory.cameras.iter().map(|camera| {
        assert!(camera.link.is_err() && camera.state.is_err());
        (camera.serial.as_str(), camera.connector, camera.channel)
    });
    assert_eq!(cameras.collect::<Vec<_>>(), [("32", 2, 2), ("31", 4, 0)]);
}

#[test]
fn identity_scan_keeps_the_release_report_even_on_failure() {
    let fake = installed();
    fake.state().bank.outputs = "in";
    let search = Driver::new(fake).identities();
    assert!(search.found.is_ok());
    let report = search.released.unwrap();
    assert!(report.triggers_stopped.is_err() && report.acknowledgement_low.is_err());

    let fake = installed();
    fake.state().open_error = Some((Error::AmbiguousCameras, OutputState::Grounded));
    fake.state().bank.outputs = "in";
    let search = Driver::new(fake).identities();
    assert!(search.found.is_err());
    assert!(!search.released.unwrap().outputs_are_safe());

    let fake = installed();
    fake.state().open_error = Some((Error::BoardInUse, OutputState::Untouched));
    let search = Driver::new(fake.clone()).identities();
    assert!(search.found.is_err() && search.released.is_none());
    assert_eq!(fake.state().calls, ["scan"]);
}

#[test]
fn a_search_reads_all_cameras_and_changes_none() {
    let fake = installed();
    fake.put(2, p::ACQUISITION_FRAME_RATE_ENABLE, true);
    // Another program left 2 by 2 binning on. The region starts at (16, 32).
    fake.put(2, p::WIDTH_MAX, 1224);
    fake.put(2, p::HEIGHT_MAX, 1024);
    fake.put_range(2, p::OFFSET_X, (0, 200, Some(4)));
    fake.put_range(2, p::OFFSET_Y, (0, 256, Some(2)));
    fake.put_range(2, p::WIDTH, (8, 1208, Some(4)));
    fake.put_range(2, p::HEIGHT, (6, 992, Some(2)));
    let discovery = Driver::new(fake.clone()).discover();
    assert!(discovery.released.unwrap().outputs_are_safe());
    assert!(fake.is_given_back());
    let calls = fake.state().calls.clone();
    assert_eq!(calls[0], "open parallel None []");
    let writes: Vec<_> = calls
        .iter()
        .filter(|call| call.starts_with("write"))
        .collect();
    assert_eq!(
        writes,
        [
            "write 0 TriggerState SyncStop",
            "write 2 TriggerState SyncStop",
            "write 0 TriggerOutSelectFrontGPO0 GND",
            "write 0 TriggerOutSelectFrontGPO1 GND",
        ]
    );
    let inventory = discovery.found.unwrap();
    assert_eq!(inventory.board.serial, "00ab12");
    assert_eq!(inventory.connection.unwrap().current, PCIE_3_X8);
    let places = inventory.cameras.iter();
    let places: Vec<_> = places
        .map(|camera| (camera.serial.as_str(), camera.connector, camera.channel))
        .collect();
    assert_eq!(places, [("32", 2, 2), ("31", 4, 0)]);
    assert_eq!(inventory.cameras[0].link, Ok("CXP12_X3".to_owned()));

    let state = inventory.cameras[0].state.as_ref().unwrap();
    let expected = CurrentSettings {
        offset_x: Ok(16),
        offset_y: Ok(32),
        width: Ok(1024),
        height: Ok(768),
        pixel_format: Ok("Mono10".to_owned()),
        exposure_time_us: Ok(501.0),
        gain_db: Ok(511.0),
        black_level: Ok(521.0),
        gamma: Ok(531.0),
        reverse_horizontal: Ok(false),
        reverse_vertical: Ok(true),
        acquisition_frame_rate_enable: Ok(true),
    };
    assert_eq!(state.settings, expected);
    let limits = state.limits.as_ref().unwrap();
    assert_eq!((limits.sensor_hz, limits.link_hz), (260.0, 240.0));
    assert_eq!((limits.exposure_us, limits.readout_us), (501.0, 4_700.0));
    let shown = |range: &Fact<SettingRange>| {
        let range = range.as_ref().unwrap();
        (range.lowest, range.highest, range.step)
    };
    let ranges = &state.ranges;
    // Changing the region can use the entire binned image.
    assert_eq!(shown(&ranges.offset_x), (0.0, 1223.0, Some(4.0)));
    assert_eq!(shown(&ranges.offset_y), (0.0, 1023.0, Some(2.0)));
    assert_eq!(shown(&ranges.width), (8.0, 1224.0, Some(4.0)));
    assert_eq!(shown(&ranges.height), (6.0, 1024.0, Some(2.0)));
    let other = inventory.cameras[1].state.as_ref().unwrap();
    assert_eq!(other.settings.acquisition_frame_rate_enable, Ok(false));
    let unbinned = &other.ranges;
    assert_eq!(shown(&unbinned.width), (8.0, 2448.0, Some(4.0)));
    assert_eq!(shown(&unbinned.height), (6.0, 2048.0, Some(2.0)));
    for (range, lowest) in [
        (&ranges.exposure_time_us, 500.0),
        (&ranges.gain_db, 510.0),
        (&ranges.black_level, 520.0),
        (&ranges.gamma, 530.0),
        (&ranges.frame_rate_hz, 540.0),
        (&ranges.pulse_width_us, 550.0),
    ] {
        assert_eq!(shown(range), (lowest, lowest + 5.0, None));
    }
    let allowed = |range: &Fact<SettingRange>| range.as_ref().unwrap().tolerance;
    let expected = p::BLACK_LEVEL.tolerance().unwrap().absolute;
    assert_eq!(allowed(&ranges.black_level), expected);
    assert_eq!(allowed(&ranges.offset_x), 0.0);
    let expected = TriggerRouting {
        area_trigger_mode: Ok("Generator".to_owned()),
        link_trigger_source: Ok("0".to_owned()),
        trigger_state: Ok("SyncStop".to_owned()),
        pulse_width_us: Ok(551.0),
    };
    assert_eq!(state.trigger, expected);
}

#[test]
fn a_search_rejects_an_impossible_maximum_without_losing_the_other_axis() {
    // The current region needs at least 32 + 768 rows including the offset.
    // At 2^53 a region ending one pixel beyond the image rounds down to the maximum.
    for height in [i64::MIN, 0, 799, 1 << 53, i64::MAX] {
        let fake = installed();
        fake.put(2, p::HEIGHT_MAX, height);
        let discovery = Driver::new(fake.clone()).discover();
        assert!(discovery.released.unwrap().outputs_are_safe());
        assert!(fake.is_given_back());
        let inventory = discovery.found.unwrap();
        let state = inventory.cameras[0].state.as_ref().unwrap();
        assert_eq!(state.settings.height, Ok(768));
        assert_eq!(state.settings.offset_y, Ok(32));
        assert!(state.ranges.width.is_ok() && state.ranges.offset_x.is_ok());
        for range in [&state.ranges.height, &state.ranges.offset_y] {
            let error = range.as_ref().unwrap_err().to_string();
            assert!(error.contains("HeightMax"), "{error}");
        }
    }
}

#[test]
fn a_search_uses_the_minimum_region_when_the_current_size_is_missing() {
    // Fail just the reading, leaving the limits of Width available.
    // Inject the failure by call number on a single channel, independently
    // of the order in which the other workers would have run.
    let one_camera = || {
        let fake = installed();
        fake.state().cameras.retain(|camera| camera.dma == 2);
        fake
    };
    let baseline = one_camera();
    Driver::new(baseline.clone()).discover().found.unwrap();
    let width_read = baseline
        .state()
        .calls
        .iter()
        .position(|call| call == "read 2 Width")
        .unwrap();
    for (x, maximum, fits) in [(0, 4, false), (16, 20, false), (16, 24, true)] {
        let fake = one_camera();
        fake.put(2, p::OFFSET_X, x);
        fake.put(2, p::WIDTH_MAX, maximum);
        fake.state().trouble = Some((width_read, Trouble::Error));
        let discovery = Driver::new(fake).discover();
        assert!(discovery.released.unwrap().outputs_are_safe());
        let inventory = discovery.found.unwrap();
        let state = inventory.cameras[0].state.as_ref().unwrap();
        assert!(state.settings.width.is_err());
        assert_eq!(state.settings.offset_x, Ok(x as u64));
        assert!(state.ranges.height.is_ok() && state.ranges.offset_y.is_ok());
        let ranges = &state.ranges;
        if fits {
            let width = ranges.width.as_ref().unwrap();
            assert_eq!((width.lowest, width.highest), (8.0, 24.0));
            assert_eq!(ranges.offset_x.as_ref().unwrap().highest, 23.0);
        } else {
            assert!(ranges.width.is_err() && ranges.offset_x.is_err());
        }
    }
}

#[test]
fn a_search_shows_what_it_can() {
    // One width and the connection of the board cannot be read.
    let fake = installed();
    fake.state().connection = None;
    fake.state().unreadable = vec![(2, p::WIDTH.name())];
    let discovery = Driver::new(fake).discover();
    assert!(discovery.released.unwrap().outputs_are_safe());
    let inventory = discovery.found.unwrap();
    assert_eq!(inventory.connection, None);
    let state = inventory.cameras[0].state.as_ref().unwrap();
    let error = state.settings.width.as_ref().unwrap_err().to_string();
    let expected = "could not read camera 32 parameter Width: ";
    assert!(error.starts_with(expected), "{error}");
    assert_eq!(state.settings.height, Ok(768));
    assert_eq!(state.limits.as_ref().unwrap().link_hz, 240.0);
    assert!(state.ranges.height.is_ok());
    assert!(inventory.cameras[1].state.is_ok());

    // No camera at all is no error, a board that does not open is.
    let fake = Fake::new(&[]);
    let discovery = Driver::new(fake).discover();
    assert_eq!(discovery.found.unwrap().cameras, []);
    let fake = installed();
    fake.state().open_error = Some((Error::BoardInUse, OutputState::Untouched));
    let discovery = Driver::new(fake).discover();
    assert!(discovery.found.is_err() && discovery.released.is_none());
}

#[test]
fn a_search_reports_the_reference_and_clock_independently_of_safe_release() {
    for unreadable in [false, true] {
        let fake = installed();
        // Only the reference input is low.
        fake.put(0, p::FRONT_INPUTS, 0b1101);
        if unreadable {
            fake.state().unreadable = vec![(0, p::FRONT_INPUTS.name())];
        }
        fake.state().clock_hz = 125_000_000;
        let discovery = Driver::new(fake.clone()).discover();
        let report = discovery.released.unwrap();
        assert!(report.outputs_are_safe() && report.released.is_ok());
        assert!(fake.is_given_back());

        let found = discovery.found.unwrap();
        if unreadable {
            let error = found.front_reference_high.unwrap_err().to_string();
            assert!(error.contains(p::FRONT_INPUTS.name()), "{error}");
        } else {
            assert_eq!(found.front_reference_high, Ok(false));
        }
        assert_eq!(found.cameras.len(), 2);
        let calls = &fake.state().calls;
        for camera in found.cameras {
            assert!(calls.contains(&format!("clock {}", camera.channel)));
            assert_eq!(camera.state.unwrap().transfer_clock_hz, Ok(125_000_000));
        }
    }
}

#[test]
fn a_search_reports_the_other_timings_when_one_is_missing() {
    for (missing, known) in [
        (p::EXPOSURE_TIME.name(), ["260 Hz", "240 Hz", "4700 us"]),
        (
            p::RESULTING_ACQUISITION_FRAME_RATE.name(),
            ["501 us", "240 Hz", "4700 us"],
        ),
        (
            p::RESULTING_TRANSFER_FRAME_RATE.name(),
            ["501 us", "260 Hz", "4700 us"],
        ),
        (
            p::SENSOR_READOUT_TIME.name(),
            ["501 us", "260 Hz", "240 Hz"],
        ),
    ] {
        let fake = installed();
        fake.state().unreadable = vec![(2, missing)];
        let found = Driver::new(fake).discover().found.unwrap();
        let state = found.cameras[0].state.as_ref().unwrap();
        assert_eq!(state.settings.width, Ok(1024));
        assert!(state.ranges.frame_rate_hz.is_ok());
        let error = state.limits.as_ref().unwrap_err().to_string();
        assert!(error.contains(missing), "{error}");
        assert!(
            known.iter().all(|reading| error.contains(reading)),
            "{error}"
        );
    }
}

/// The description of a camera with these pixel formats.
fn description(formats: &[&str]) -> Vec<u8> {
    let entry = |name| format!("<EnumEntry Name=\"{name}\"><Value>1</Value></EnumEntry>");
    let entries: String = formats.iter().map(entry).collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
         <RegisterDescription xmlns=\"urn:synthetic\"><Group>\
         <Enumeration Name=\"TestFormat\"><EnumEntry Name=\"Mono10\"/></Enumeration>\
         <!-- <EnumEntry Name=\"Mono10\"/> -->\
         <Enumeration Name=\"PixelFormat\"><ToolTip>Mono10</ToolTip>{entries}</Enumeration>\
         </Group></RegisterDescription>"
    )
    .into_bytes()
}

#[test]
fn a_search_shows_the_supported_ones_of_the_described_pixel_formats() {
    let formats = |xml: Vec<u8>| {
        let fake = installed();
        fake.state().xml.insert(2, xml);
        let found = Driver::new(fake).discover().found.unwrap();
        let state = found.cameras.into_iter().next().unwrap().state.unwrap();
        // Whatever the description is like.
        assert_eq!(state.settings.width, Ok(1024));
        state.pixel_formats
    };
    let described = description(&["Mono12", "BayerRG8", "Mono8"]);
    assert_eq!(
        formats(described),
        Ok(vec![PixelFormat::Mono8, PixelFormat::Mono12])
    );
    assert_eq!(formats(description(&["BayerRG8"])), Ok(vec![]));
    for xml in [&b"<a><b></a>"[..], b"<a/>", b"\xff"] {
        let error = formats(xml.to_owned()).unwrap_err().to_string();
        let expected = "cannot use the description of camera 32: ";
        assert!(error.starts_with(expected), "{error}");
    }
    let missing = installed();
    missing.state().xml.remove(&2);
    let found = Driver::new(missing).discover().found.unwrap();
    let state = found.cameras[0].state.as_ref().unwrap();
    let error = state.pixel_formats.as_ref().unwrap_err().to_string();
    assert!(error.starts_with("camera 32 (DMA channel 2): "), "{error}");
}

#[test]
fn an_error_of_the_library_says_what_to_do() {
    let search = |error| {
        let fake = installed();
        fake.state().open_error = Some((error, OutputState::Untouched));
        Driver::new(fake).discover().found.unwrap_err().to_string()
    };
    let older = search(Error::UnsupportedSdk {
        version: "5.11.5".into(),
    });
    for step in [
        "install Framegrabber SDK 5.11.10 or later",
        "set BASLER_FG_SDK_DIR to its absolute path",
        "installed cam-recorder by its full path with `self update --cameras`",
    ] {
        assert!(older.contains(step), "{older}");
    }
    let boards = |found: &str| {
        search(Error::BoardCount {
            found: found.to_owned(),
        })
    };
    let connect = Error::Driver {
        channel: Some(1),
        fault: Fault {
            operation: Operation::ConnectCamera,
            ..fault("synthetic reason")
        },
    };
    for (text, cause, advice) in [
        (boards("0"), "no frame grabber found", "plugged in"),
        (boards("2"), "found 2", "remove"),
        (
            search(Error::BuiltWithoutSdk),
            "without the Framegrabber SDK",
            "installed cam-recorder by its full path with `self update --cameras`",
        ),
        (
            search(Error::UnsupportedBoard {
                model: "other".into(),
            }),
            "unsupported frame grabber other",
            "use an imaWorx CXP-12 Quad",
        ),
        (
            search(Error::UnsupportedSdk {
                version: "5.11.9".into(),
            }),
            "unsupported Framegrabber SDK 5.11.9",
            "install Framegrabber SDK 5.11.10 or later",
        ),
        (
            search(Error::AmbiguousCameras),
            "ambiguous",
            "one camera at a time",
        ),
        (
            search(connect),
            "on DMA channel 1 does not connect",
            "cables of all cameras",
        ),
    ] {
        assert!(text.contains(cause) && text.contains(advice), "{text}");
    }
}

/// Another program or another model can leave a camera like this.
#[test]
fn a_fact_that_cannot_be_read_hides_no_other() {
    let look = |fake: Fake| {
        let found = Driver::new(fake).discover().found.unwrap();
        let [camera, _] = <[_; 2]>::try_from(found.cameras).unwrap();
        camera.state.unwrap()
    };
    let good = look(installed());

    let fake = installed();
    fake.state().unreadable = vec![(2, p::ACQUISITION_FRAME_RATE_ENABLE.name())];
    let mut state = look(fake);
    assert!(state.settings.acquisition_frame_rate_enable.is_err());
    state.settings.acquisition_frame_rate_enable = Ok(false);
    assert_eq!(state, good);

    let fake = installed();
    fake.state().unreadable = vec![(2, p::GAMMA.name())];
    let state = look(fake);
    assert!(state.settings.gamma.is_err() && state.ranges.gamma.is_err());
    let settings = CurrentSettings {
        gamma: good.settings.gamma.clone(),
        ..state.settings
    };
    let ranges = SettingRanges {
        gamma: good.ranges.gamma.clone(),
        ..state.ranges
    };
    assert_eq!(
        CameraState {
            settings,
            ranges,
            ..state
        },
        good
    );

    let fake = installed();
    fake.state().unreadable = vec![(2, p::WIDTH_MAX.name())];
    let state = look(fake);
    for range in [&state.ranges.width, &state.ranges.offset_x] {
        let error = range.as_ref().unwrap_err().to_string();
        assert!(error.contains("WidthMax"), "{error}");
    }
    assert_eq!(state.ranges.offset_y, good.ranges.offset_y);
    assert_eq!(state.ranges.height, good.ranges.height);
    assert_eq!(state.settings, good.settings);

    let fake = installed();
    fake.put_unlisted(2, p::PIXEL_FORMAT, "BayerRG8");
    let state = look(fake);
    assert_eq!(state.settings.pixel_format, Ok("BayerRG8".to_owned()));
    let pixel_format = good.settings.pixel_format.clone();
    let settings = CurrentSettings {
        pixel_format,
        ..state.settings
    };
    assert_eq!(settings, good.settings);
}

/// A failed disconnect leaves the SDK holding the board even with both outputs grounded.
#[test]
fn a_failed_disconnect_after_partial_connection_prevents_the_bank_read() {
    let failed = || {
        let connection = |channel, operation, code, message: &str| Error::Driver {
            channel: Some(channel),
            fault: Fault {
                operation,
                library: basler_framegrabber::Library::SisoGenicam,
                code,
                message: message.to_owned(),
            },
        };
        let error = Error::Cleanup {
            cause: Some(Box::new(connection(
                1,
                Operation::ConnectCamera,
                -1010,
                "No Interface",
            ))),
            failures: vec![connection(
                0,
                Operation::DisconnectCamera,
                -1015,
                "still connected",
            )],
        };
        let fake = Fake::new(&SERIALS);
        fake.state().open_error = Some((error, OutputState::Grounded));
        fake
    };
    let check_release = |report: ReleaseReport| {
        let error = report.released.unwrap_err().to_string();
        assert!(
            error.contains("DMA channel 0") && error.contains("-1015"),
            "{error}"
        );
        assert!(report.triggers_stopped.is_err() && report.acknowledgement_low.is_err());
    };

    let fake = failed();
    let search = Driver::new(fake.clone()).discover();
    assert_eq!(fake.state().calls, ["open parallel None []"]);
    let cause = search.found.unwrap_err().to_string();
    assert!(
        cause.contains("DMA channel 1") && cause.contains("-1010"),
        "{cause}"
    );
    check_release(search.released.unwrap());

    let fake = failed();
    let cleanup = Driver::new(fake.clone()).clean_up();
    assert_eq!(fake.state().calls, ["open for cleanup"]);
    let reason = cleanup.triggers_stopped.as_ref().unwrap_err().to_string();
    assert!(
        reason.contains("GPIO") && reason.contains("-1010"),
        "{reason}"
    );
    check_release(cleanup);

    // A survey has already checked the bank before opening.
    let fake = failed();
    let Err(failure) = Driver::new(fake.clone()).survey() else {
        panic!("survey succeeded with a failed connection");
    };
    assert_eq!(
        fake.state().calls,
        ["front GPIO bank 0", "open parallel None []"]
    );
    let report = failure.released.unwrap();
    assert!(report.outputs_are_safe() && report.released.is_err());
}

#[test]
fn a_failed_close_after_discovery_keeps_the_output_failure_and_skips_the_bank_read() {
    for search in [Driver::<Fake>::discover, Driver::<Fake>::identities] {
        let fake = installed();
        fake.state().trigger_output_stays = true;
        let discovery = search(Driver::new(fake.clone()));
        assert!(discovery.found.is_ok());
        assert_eq!(fake.state().calls.last().unwrap(), "close 0");
        let report = discovery.released.unwrap();
        let trigger = report.triggers_stopped.unwrap_err().to_string();
        assert!(trigger.contains("TriggerOutSelectFrontGPO0"), "{trigger}");
        assert!(report.acknowledgement_low.is_err());
        assert!(report.released.is_err());
    }
}

#[test]
fn a_cleanup_tries_every_step_and_reports_each() {
    let fake = Fake::new(&SERIALS);
    let report = Driver::new(fake.clone()).clean_up();
    assert!(report.outputs_are_safe() && report.released.is_ok());
    let calls = fake.state().calls.clone();
    assert_eq!(
        calls,
        [
            "open for cleanup",
            "write 0 TriggerState SyncStop",
            "write 1 TriggerState SyncStop",
            "write 0 TriggerOutSelectFrontGPO0 GND",
            "write 0 TriggerOutSelectFrontGPO1 GND",
            "close 0",
            "front GPIO bank 0",
        ]
    );
    for number in 1..calls.len() {
        let fake = Fake::new(&SERIALS);
        fake.state().trouble = Some((number, Trouble::Error));
        let report = Driver::new(fake.clone()).clean_up();
        let expected_calls = if number == 5 { &calls[..6] } else { &calls[..] };
        assert_eq!(fake.state().calls, expected_calls);
        let failed = [
            report.triggers_stopped.is_err(),
            report.acknowledgement_low.is_err(),
            report.released.is_err(),
        ];
        // A failed close rules out a bank check, so neither level is known.
        let expected = [
            [1, 2, 3, 5, 6].contains(&number),
            [4, 5, 6].contains(&number),
            number == 5,
        ];
        assert_eq!(failed, expected, "{}", calls[number]);
    }
}

/// The vendor's tool crashes too often while this process has the board open. A start reads the
/// bank before, and whoever makes the outputs safe does that first.
#[test]
fn the_bank_is_read_once_and_never_while_the_board_is_open() {
    let bank = "front GPIO bank 0";
    let order = |fake: &Fake| {
        let calls = fake.state().calls.clone();
        let short = calls.iter().map(|call| call.split(' ').next().unwrap());
        let steps = short.filter(|step| ["open", "close", "front"].contains(step));
        assert_eq!(calls.iter().filter(|call| *call == bank).count(), 1);
        steps.map(str::to_owned).collect::<Vec<_>>()
    };
    let fake = Fake::new(&SERIALS);
    let _cameras = cameras(&fake);
    assert_eq!(order(&fake), ["front", "open"]);

    let fake = Fake::new(&SERIALS);
    fake.state().bank.outputs = "in";
    error(open(&fake));
    assert_eq!(order(&fake), ["front", "open", "close"]);

    let fake = Fake::new(&SERIALS);
    fake.state().open_error = Some((Error::AmbiguousCameras, OutputState::Grounded));
    error(open(&fake));
    assert_eq!(order(&fake), ["front", "open"]);

    let fake = installed();
    assert!(Driver::new(fake.clone()).discover().found.is_ok());
    assert_eq!(order(&fake), ["open", "close", "front"]);

    let fake = Fake::new(&SERIALS);
    assert!(Driver::new(fake.clone()).clean_up().outputs_are_safe());
    assert_eq!(order(&fake), ["open", "close", "front"]);
}

/// Both end themselves after [`SHORT_RUN_LIMIT`], whatever they have found until then. The
/// tool that reads the bank can take longer.
#[test]
fn a_slow_reading_of_the_bank_leaves_a_search_and_a_cleanup_time_to_report() {
    let works: [fn(Driver<Fake>); 2] = [
        |driver| drop(driver.discover()),
        |driver| drop(driver.clean_up()),
    ];
    for work in works {
        for is_found in [true, false] {
            let fake = installed();
            let opening = Duration::from_millis(50);
            fake.state().opening_takes = opening;
            if !is_found {
                let error = Error::AmbiguousCameras;
                fake.state().open_error = Some((error, OutputState::Grounded));
            }
            work(Driver::new(fake.clone()));
            let state = fake.state();
            let longest = state.longest_bank_read;
            assert!(longest > Duration::from_secs(2));
            // The opening has used some of the time already.
            assert!(longest + opening <= SHORT_RUN_LIMIT - Duration::from_secs(1));
            // All cameras are known before.
            let bank = state
                .calls
                .iter()
                .position(|call| call == "front GPIO bank 0");
            let last_read = state
                .calls
                .iter()
                .rposition(|call| call.starts_with("read"));
            assert!(bank > last_read);
        }
    }
}

/// Devices that listen to it can still see a high level, although no pulse comes any more.
#[test]
fn an_output_for_the_pulses_that_is_not_at_ground_is_not_safe() {
    let check = |error: CameraError| {
        let text = error.to_string();
        assert!(text.contains("TriggerOutSelectFrontGPO0"), "{text}");
    };
    // The opening ends after this output has got its signal.
    let fake = Fake::new(&SERIALS);
    fake.put(0, p::RESULTING_TRANSFER_FRAME_RATE, 105.0);
    fake.state().trigger_output_stays = true;
    let report = error(open(&fake)).released.unwrap();
    assert!(!report.outputs_are_safe());
    check(report.triggers_stopped.unwrap_err());

    let fake = Fake::new(&SERIALS);
    let cameras = cameras(&fake);
    fake.state().trigger_output_stays = true;
    cameras.stop_triggers().unwrap();
    check(cameras.ground_trigger_output().unwrap_err());
}

/// With inverted outputs ground is a high level.
#[test]
fn ground_proves_nothing_with_another_front_gpio_bank() {
    let inverted = || {
        let fake = Fake::new(&SERIALS);
        fake.state().bank.outputs = "in";
        fake
    };
    let unsafe_outputs = |report: ReleaseReport| {
        assert!(!report.outputs_are_safe());
        for output in [report.triggers_stopped, report.acknowledgement_low] {
            let error = output.unwrap_err().to_string();
            assert!(error.contains("settings are se,pu,in"), "{error}");
        }
        assert_eq!(report.released, Ok(()));
    };
    let fake = inverted();
    unsafe_outputs(*error(open(&fake)).released.unwrap());
    // The other settings can only be better.
    assert!(fake.is_given_back());

    let fake = inverted();
    unsafe_outputs(Driver::new(fake.clone()).clean_up());
    assert!(fake.is_given_back());

    let fake = inverted();
    let discovery = Driver::new(fake.clone()).discover();
    assert!(discovery.found.is_ok());
    unsafe_outputs(discovery.released.unwrap());
    assert!(fake.is_given_back());

    // The library has set the outputs to ground, and then it did not find a camera.
    let fake = inverted();
    let missing = Error::MissingCameras {
        missing: vec!["10001".to_owned()],
        found: vec![],
    };
    fake.state().open_error = Some((missing, OutputState::Grounded));
    unsafe_outputs(*error(open(&fake)).released.unwrap());
}

#[test]
fn channels_overlap_during_both_start_and_stop() {
    // Neither call can complete before the other starts. A serial loop
    // fails at the deadline instead of hanging the test.
    let together = || {
        let arrived = Mutex::new([false; 2]);
        let changed = Condvar::new();
        Arc::new(move |channel: u32| {
            let mut here = arrived.lock().unwrap();
            assert!(!here[channel as usize]);
            here[channel as usize] = true;
            changed.notify_all();
            let (here, _) = changed
                .wait_timeout_while(here, Duration::from_secs(3), |here| {
                    !here.iter().all(|v| *v)
                })
                .unwrap();
            assert_eq!(*here, [true; 2]);
        })
    };
    let fake = Fake::new(&SERIALS);
    let cameras = cameras(&fake);
    fake.state().on_acquisition = Some(together());
    cameras.start_acquisition().unwrap();
    assert_eq!(fake.state().acquiring.len(), 2);
    fake.state().on_acquisition = Some(together());
    cameras.stop_acquisition().unwrap();
    assert!(fake.state().acquiring.is_empty());
    cameras.close().unwrap();
    assert!(fake.is_given_back());
}

#[test]
fn simultaneous_layout_errors_report_the_first_dma_channel() {
    let fake = Fake::new(&[SERIALS[1], SERIALS[0]]);
    let cameras = cameras(&fake);
    for channel in [0, 1] {
        fake.put(channel, p::WIDTH, 8192);
    }
    assert!(matches!(
        cameras.start_acquisition(),
        Err(CameraError::SettingDiffers {
            camera: Some(Camera2),
            ..
        })
    ));
    assert!(fake.state().acquiring.is_empty());
    cameras.stop_acquisition().unwrap();
    cameras.close().unwrap();
    assert!(fake.is_given_back());
}

#[test]
fn each_start_requires_the_layout_approved_for_that_camera() {
    // Camera 1 is on the second DMA channel. Either camera can already
    // be listening when the other refuses to start.
    for (camera, expected, actual) in [
        (Camera1, "1024 x 768 Mono12", "1024 x 768 Mono10"),
        (Camera2, "1280 x 512 Mono12", "8192 x 4096 Mono12"),
    ] {
        let fake = Fake::new(&[SERIALS[1], SERIALS[0]]);
        let cameras = cameras(&fake);
        if camera == Camera1 {
            cameras.start_acquisition().unwrap();
            cameras.stop_acquisition().unwrap();
            // The samples still occupy two bytes each.
            fake.put(1, p::PIXEL_FORMAT, p::PixelFormat::Mono10);
        } else {
            // The original buffer count would now require 2 GiB.
            fake.put(0, p::WIDTH, 8192);
            fake.put(0, p::HEIGHT, 4096);
        }
        assert_eq!(
            cameras.start_acquisition(),
            Err(CameraError::SettingDiffers {
                camera: Some(camera),
                setting: "image layout at start".into(),
                requested: expected.into(),
                actual: actual.into(),
            })
        );
        let other_channel = if camera == Camera1 { 0 } else { 1 };
        assert_eq!(fake.state().acquiring, [(other_channel, 32)].into());
        for channel in [0, 1] {
            assert_eq!(
                fake.get(channel, p::TRIGGER_STATE),
                Some(Reading::Known(TriggerState::SyncStop))
            );
        }
        cameras.stop_acquisition().unwrap();
        cameras.close().unwrap();
        assert!(fake.is_given_back());
    }
}

#[test]
fn a_stop_reaches_every_camera_although_one_fails() {
    let fake = Fake::new(&SERIALS);
    let cameras = cameras(&fake);
    cameras.start_acquisition().unwrap();
    // The images of 150 ms at 210 Hz.
    assert_eq!(fake.state().acquiring, [(0, 32), (1, 32)].into());
    cameras.start_triggers().unwrap();
    let state = |channel| fake.get(channel, p::TRIGGER_STATE);
    // Only the generator that both listen to.
    assert_eq!(state(1), Some(Reading::Known(TriggerState::Active)));
    assert_eq!(state(0), Some(Reading::Known(TriggerState::SyncStop)));

    let fail_after = |successful: usize| {
        let mut state = fake.state();
        state.trouble = Some((state.calls.len() + successful, Trouble::Error));
    };
    let before = fake.state().calls.len();
    fail_after(0);
    assert!(cameras.stop_triggers().is_err());
    assert_eq!(
        &fake.state().calls[before..],
        [
            "write 1 TriggerState SyncStop",
            "write 0 TriggerState SyncStop"
        ]
    );
    assert_eq!(state(1), Some(Reading::Known(TriggerState::Active)));
    // A second stop reaches the active generator before trouble on the idle one.
    fail_after(1);
    assert!(cameras.stop_triggers().is_err());
    assert_eq!(state(1), Some(Reading::Known(TriggerState::SyncStop)));
    let before = fake.state().calls.len();
    fail_after(0);
    assert!(cameras.stop_acquisition().is_err());
    {
        let state = fake.state();
        let calls = &state.calls[before..];
        let failed = match calls[0].as_str() {
            "stop 0" => 0,
            "stop 1" => 1,
            other => panic!("unexpected call {other}"),
        };
        assert_eq!(calls[1], format!("stop {}", 1 - failed));
        assert_eq!(state.acquiring, [(failed, 32)].into());
    }
    cameras.stop_acquisition().unwrap();
    cameras.close().unwrap();
    assert!(fake.state().closed);
}

#[test]
fn empty_polls_use_the_generator_period_and_keep_the_callers_deadline() {
    for (rate, readback, expected_ns) in [(60.0, 60.000005, 16_666_665), (210.0, 210.0, 4_761_904)]
    {
        let fake = Fake::new(&SERIALS);
        let mut setup = request();
        setup.hardware.frame_rate_hz = rate;
        // Only Camera2 drives the group. The idle generator reads the request back.
        fake.state().generator_readback = Some((1, readback));
        let (cameras, opened) = Driver::new(fake.clone())
            .open(&setup)
            .unwrap_or_else(|failure| panic!("{}", failure.error));
        cameras.start_acquisition().unwrap();
        assert_eq!(opened.generator, Camera2);
        assert_eq!(opened.applied.frame_rate_hz, readback);
        let period = Duration::from_nanos(expected_ns);
        let deadline = Instant::now() + Duration::from_millis(1);
        for (camera, channel) in [(Camera1, 0), (Camera2, 1)] {
            assert!(cameras.wait_image(camera, deadline).unwrap().is_none());
            assert_eq!(fake.state().last_wait, Some((channel, deadline, period)));
        }
        cameras.stop_acquisition().unwrap();
        cameras.close().unwrap();
    }
}

#[test]
fn images_arrive_with_their_facts_or_with_what_was_wrong() {
    let fake = Fake::new(&SERIALS);
    let cameras = cameras(&fake);
    cameras.start_acquisition().unwrap();
    let frame = Frame {
        session: 1,
        number: 7,
        missing_before: 2,
        lost_since_start: 5,
        ticks: 123_456,
        bytes: 6,
    };
    fake.state().images.insert(1, [frame].into());
    let wait = |camera: CameraName| cameras.wait_image(camera, Instant::now());
    assert_eq!(cameras.waiting_images(Camera2), Ok(1));
    assert_eq!(cameras.lost_images(Camera2), Ok(31));
    assert!(wait(Camera1).unwrap().is_none());
    let image = wait(Camera2).unwrap().unwrap();
    let facts = image.facts();
    assert_eq!((facts.number, facts.transferred_ns), (7, 123_456));
    assert_eq!((facts.missing_before, facts.lost), (2, 5));
    assert_eq!(image.pixels(), [1; 6]);
    image.release().unwrap();
    assert!(wait(Camera2).unwrap().is_none());

    let failed_buffer = ImageStatus::FailedBuffer;
    let short = Error::TransferSize {
        channel: 1,
        number: 8,
        expected: 6,
        actual: 4,
    };
    let not_returned = Error::Cleanup {
        cause: Some(Box::new(short.clone())),
        failures: vec![Error::BufferNotReturned {
            channel: 1,
            fault: fault("occupied"),
        }],
    };
    let driver = Error::Driver {
        channel: Some(1),
        fault: fault("no transfer"),
    };
    for (error, number, status, code, text) in [
        (short, Some(8), ImageStatus::Incomplete, None, "camera2"),
        (
            not_returned,
            Some(8),
            ImageStatus::Incomplete,
            None,
            "occupied",
        ),
        (
            Error::MissingTimestamp {
                channel: 1,
                number: 9,
            },
            Some(9),
            failed_buffer,
            None,
            "camera2",
        ),
        (
            Error::Discontinuity {
                channel: 1,
                previous: 9,
                actual: 3,
            },
            Some(3),
            failed_buffer,
            None,
            "camera2",
        ),
        (driver, None, failed_buffer, Some(-7), "no transfer"),
    ] {
        fake.state().image_error = Some(error);
        let Err(image) = wait(Camera2) else {
            panic!("it was delivered");
        };
        assert_eq!(
            (image.number, image.status, image.error_code),
            (number, status, code)
        );
        assert!(image.error.to_string().contains(text), "{}", image.error);
    }
}

#[test]
fn counters_come_from_the_channel_that_counts() {
    let fake = Fake::new(&SERIALS);
    let cameras = cameras(&fake);
    let count = |channel, counter: Counter, count| {
        let mut state: std::sync::MutexGuard<'_, State> = fake.state();
        state.counts.insert((channel, counter.name()), count);
    };
    for channel in 0..2 {
        let base = 10 * (channel + 1);
        count(channel, Counter::PacketBufferOverflows, Count::Valid(base));
        count(channel, Counter::FramesLost, Count::Overflowed);
        count(channel, Counter::TriggerAcksMissing, Count::Valid(base + 3));
        count(channel, Counter::TriggersSkipped, Count::Valid(base + 6));
        count(channel, Counter::ErrorsCorrected, Count::Valid(base + 7));
        count(channel, Counter::ErrorsUncorrected, Count::Valid(base + 8));
        count(channel, Counter::CrcErrors, Count::Valid(base + 9));
        count(channel, Counter::PulsesIn, Count::Valid(base + 4));
        count(channel, Counter::PulsesOut, Count::Valid(base + 5));
    }
    fake.put(1, p::TRIGGER_EXCEEDED_PERIOD_LIMITS, true);
    let value = CounterReading::Value;
    let idle = |raw| CounterReading::Value(raw).of_idle_generator();
    let unreadable = |camera| {
        let text = format!(
            "could not read {camera} parameter CxpCameraFrameCorruptCount: could not read a \
             parameter (fglib5 -7: not readable)"
        );
        CounterReading::unavailable(text, None)
    };
    let of_listener = CameraCounters {
        packet_buffer_overflows: value(10),
        frames_lost: CounterReading::Overflowed,
        // It cannot be read, which is no error.
        frames_corrupt: unreadable(Camera1),
        trigger_acks_missing: value(13),
        triggers_skipped: value(16),
        errors_corrected: value(17),
        errors_uncorrected: value(18),
        crc_errors: value(19),
        period_limit_exceeded: value(0),
        pulses_in: value(14),
        pulses_out: idle(15),
        missed_triggers: idle(70),
        missing_response: idle(0),
    };
    assert_eq!(cameras.counters(Camera1), of_listener);
    let of_generator = CameraCounters {
        packet_buffer_overflows: value(20),
        trigger_acks_missing: value(23),
        triggers_skipped: value(26),
        errors_corrected: value(27),
        errors_uncorrected: value(28),
        crc_errors: value(29),
        period_limit_exceeded: value(1),
        pulses_in: value(24),
        pulses_out: value(25),
        missed_triggers: value(71),
        missing_response: value(1),
        frames_corrupt: unreadable(Camera2),
        ..of_listener
    };
    assert_eq!(cameras.counters(Camera2), of_generator);
    assert_eq!(cameras.pulse_count(), Ok(25));
}

#[test]
fn the_counters_of_a_camera_come_from_its_own_channel() {
    let fake = Fake::new(&SERIALS);
    let cameras = cameras(&fake);
    let counters = vec![("ControlPacketCrc", Some(12)), ("ConnectionLockLoss", None)];
    fake.state().link_errors.insert(1, counters);
    let counts = cameras.link_errors(Camera2).unwrap();
    assert_eq!(counts["ControlPacketCrc"], Ok(12));
    let error = counts["ConnectionLockLoss"].clone().unwrap_err();
    let text = error.to_string();
    assert!(text.contains("could not read camera2 parameter ConnectionLockLoss"));
    // This one has no counters, and the other one does not answer.
    fake.state().link_errors.insert(1, vec![]);
    assert_eq!(cameras.link_errors(Camera2), Ok([].into()));
    cameras.link_errors(Camera1).unwrap_err();
}

#[test]
fn front_input_and_acknowledgement_use_the_wires_of_the_rig() {
    let fake = Fake::new(&SERIALS);
    let cameras = cameras(&fake);
    for (inputs, level) in [(0b0011, true), (0b1110, false)] {
        fake.put(0, p::FRONT_INPUTS, inputs);
        assert_eq!(cameras.front_input(), Ok(level));
    }
    let output = || fake.get(0, p::FRONT_OUTPUT_1);
    cameras.set_acknowledgement(true).unwrap();
    assert_eq!(output(), Some(Reading::Known(FrontOutput::FrontInput1)));
    cameras.set_acknowledgement(false).unwrap();
    assert_eq!(output(), Some(Reading::Known(FrontOutput::Ground)));
    // Without the reference the output would stay low and nobody would notice.
    fake.put(0, p::FRONT_INPUTS, 0b0001);
    let error = cameras.set_acknowledgement(true).unwrap_err();
    assert!(error.to_string().contains("reference is low"));
    cameras.set_acknowledgement(false).unwrap();
}

#[test]
fn errors_name_the_camera_and_both_values() {
    let fake = Fake::new(&SERIALS);
    let differs = Error::Readback {
        channel: 1,
        parameter: p::GAIN.name(),
        requested: Value::Float(1.75),
        actual: Value::Float(2.5),
        tolerance: None,
    };
    fake.state().open_error = Some((differs, OutputState::Untouched));
    // Nothing is connected to a name before the board is open.
    let CameraError::SettingDiffers {
        camera,
        setting,
        requested,
        actual,
    } = error(open(&fake)).error
    else {
        panic!("another error");
    };
    assert_eq!((camera, setting.as_str()), (None, "Gain"));
    assert_eq!((requested.as_str(), actual.as_str()), ("1.75", "2.5"));
}
