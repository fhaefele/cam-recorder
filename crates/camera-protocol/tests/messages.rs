use std::{
    collections::BTreeMap, io::Read, num::NonZeroU32, os::unix::net::UnixStream, time::Duration,
};

use cam_recorder_camera_protocol::{
    BoardConnection, BoardFacts, BoundaryReading, CameraCounters, CameraError, CameraFacts,
    CameraLimits, CameraState, CaptureEnd, CaptureFault, CaptureStart, CompletedGroup,
    CounterReading, CounterReport, CurrentSettings, Deliveries, Discovery, ExitReason, FailedImage,
    FoundCamera, Frame, FrameFacts, FromCameras, Hello, ImageStatus, Input, InputSample, Inventory,
    LinkErrorRise, MAX_MESSAGE_BYTES, MessageReader, MonotonicNanos, OpenRequest, Opened, PciLink,
    PulseReading, QuietBoundaries, ReadError, ReleaseReport, RequestedCamera, Role, Schema,
    SettingRange, SettingRanges, StartCapture, StopCapture, SwitchError, Switched, ToCameras,
    TriggerRouting, VERSION, Wire, WrongHello, encode,
};
use cam_recorder_config::{CameraReadback, CameraSettings, Hardware, Readback};
use cam_recorder_images::{FilledSlot, Grant, ImagePool, ImageShape, SlotLayout};
use cam_recorder_model::{CameraName, PixelFormat, ReadoutRegion};
use proptest::prelude::*;

/// Followed by the numbers of a grant, which only have to stay the same here.
fn grant(number: u8) -> Grant {
    let mut bytes = [number; Grant::BYTES];
    bytes[..8].copy_from_slice(b"CRGRANT2");
    Grant::from_bytes(&bytes).unwrap()
}

fn filled() -> FilledSlot {
    let mut bytes = [9; FilledSlot::BYTES];
    bytes[..8].copy_from_slice(b"CRFILLD2");
    FilledSlot::from_bytes(&bytes).unwrap()
}

fn settings(height: u64) -> CameraSettings {
    CameraSettings {
        readout_region: ReadoutRegion::new(16, 8, 640, height).unwrap(),
        exposure_time_us: 1234.5,
        gain_db: 6.25,
        black_level: -0.5,
        gamma: 0.75,
        reverse_horizontal: true,
        reverse_vertical: false,
    }
}

fn to_cameras() -> Vec<ToCameras> {
    let camera = |hardware_id: &str, height| RequestedCamera {
        hardware_id: hardware_id.to_owned(),
        settings: settings(height),
    };
    let request = OpenRequest {
        hardware: Hardware {
            board_serial: "board-ü".to_owned(),
            frame_rate_hz: 199.5,
            pulse_width_us: 40.0,
            frame_trigger_output_enabled: true,
        },
        pixel_format: PixelFormat::Mono12,
        cameras: [
            (CameraName::Camera2, camera("left", 480)),
            (CameraName::Camera4, camera("right", 320)),
        ]
        .into(),
        front_gpio_board_index: 3,
    };
    vec![
        ToCameras::Survey(request.clone()),
        ToCameras::Open(request),
        ToCameras::TakePool { handover: 31 },
        ToCameras::Grants(vec![grant(1), grant(2)]),
        ToCameras::Start(
            17,
            StartCapture {
                group_limit: Duration::from_millis(43),
                quiet: Duration::from_millis(20),
                pulse_reading_interval: Duration::from_micros(3090),
                watch_front_input: true,
            },
        ),
        ToCameras::Stop(StopCapture {
            limit: Duration::from_secs(1),
        }),
        ToCameras::ReturnPool,
        ToCameras::PulseAcknowledgement {
            length: Duration::from_micros(1500),
        },
        ToCameras::LowerAcknowledgement,
        ToCameras::FindBoundary {
            capture: 17,
            request: 1 << 41,
        },
        ToCameras::Close,
        ToCameras::Alive { read: 1 << 40 },
    ]
}

fn from_cameras() -> Vec<FromCameras> {
    let error = || CameraError::failed("no\nanswer");
    let reading = |received| BoundaryReading {
        pulse_count: Ok(65_530),
        cameras: [(
            CameraName::Camera1,
            Deliveries {
                received,
                queued: Err(error()),
            },
        )]
        .into(),
    };
    let boundaries = || QuietBoundaries {
        earlier: Some(reading(3)),
        later: reading(4),
        is_complete: true,
        is_none_on_its_way: false,
    };
    let failed = || FailedImage {
        number: Some(17),
        status: ImageStatus::Corrupt,
        error_code: Some(-2005),
        error: error(),
    };
    let switched = Switched {
        started: MonotonicNanos(70),
        completed: MonotonicNanos(80),
    };
    let report = || ReleaseReport {
        triggers_stopped: Ok(()),
        acknowledgement_low: Err(error()),
        released: Ok(()),
    };
    let facts = FrameFacts {
        number: 5,
        transferred_ns: 6,
        received: MonotonicNanos(7),
        waited: Duration::from_nanos(23),
        missing_before: 8,
        lost: 9,
    };
    vec![
        FromCameras::Surveyed(Ok(inventory())),
        FromCameras::Surveyed(Err(error())),
        FromCameras::Opened(Ok(Opened {
            board: board(),
            board_hz: Some(713.25),
            applied: Readback {
                frame_rate_hz: 199.5,
                pulse_width_us: 40.0,
                cameras: BTreeMap::from([(
                    "left".to_owned(),
                    CameraReadback {
                        pixel_format: PixelFormat::Mono10,
                        settings: settings(480),
                    },
                )]),
            },
            cameras: BTreeMap::from([(
                CameraName::Camera2,
                CameraFacts {
                    serial: "left".to_owned(),
                    model: "synthetic".to_owned(),
                    connector: 3,
                    channel: 1,
                    sensor_readout_us: 1100.0,
                    driver_buffers: 12,
                    highest_acquisition_rate_hz: 220.5,
                    highest_transfer_rate_hz: 213.5,
                    link: Ok("CXP12_X1".to_owned()),
                },
            )]),
            generator: CameraName::Camera2,
            warnings: vec!["synthetic warning".to_owned()],
        })),
        FromCameras::Opened(Err(CameraError::CamerasMissing {
            missing: vec!["left".to_owned(), "right".to_owned()],
        }
        .into())),
        FromCameras::PoolTaken { handover: 32 },
        FromCameras::Started(17, Err(CameraError::UnsettledBaseline)),
        FromCameras::Started(
            17,
            Ok(CaptureStart {
                boundaries: boundaries(),
                has_first_images: true,
            }),
        ),
        FromCameras::Stopped(
            17,
            Ok(CaptureEnd {
                boundaries: boundaries(),
                triggers_stopped: Err(error()),
                lost: [(CameraName::Camera1, Ok(2))].into(),
                has_last_counters: true,
                acquisition_stopped: Ok(()),
            }),
        ),
        FromCameras::LinkErrors(
            17,
            [
                (
                    CameraName::Camera1,
                    Ok(vec![
                        LinkErrorRise {
                            counter: "SyntheticErrors".to_owned(),
                            errors: Ok(91),
                        },
                        LinkErrorRise {
                            counter: "OtherErrors".to_owned(),
                            errors: Err(error()),
                        },
                    ]),
                ),
                (CameraName::Camera2, Err(error())),
            ]
            .into(),
        ),
        FromCameras::PoolReturned {
            handover: Some(33),
            result: Err(CameraError::NotPossibleNow("capturing".to_owned())),
        },
        FromCameras::AcknowledgementRaised(Ok(switched)),
        FromCameras::AcknowledgementRaised(Err(SwitchError {
            error: CameraError::NotPossibleNow("closing".to_owned()),
            timing: None,
        })),
        FromCameras::AcknowledgementRaised(Err(SwitchError {
            error: error(),
            timing: Some(switched),
        })),
        FromCameras::AcknowledgementLowered(Err(SwitchError {
            error: CameraError::SettingDiffers {
                camera: Some(CameraName::Camera3),
                setting: "level".to_owned(),
                requested: "low".to_owned(),
                actual: "high".to_owned(),
            },
            timing: Some(switched),
        })),
        FromCameras::Closed(Some(report())),
        FromCameras::Group(
            17,
            CompletedGroup {
                slot: filled(),
                frames: [
                    (CameraName::Camera1, Frame::Delivered(facts)),
                    (CameraName::Camera2, Frame::Missing),
                    (CameraName::Camera3, Frame::Failed(failed())),
                ]
                .into(),
                slot_ns: 150,
                copy_ns: 123_456,
                finished: MonotonicNanos(u64::MAX),
            },
        ),
        FromCameras::SlotWait(17),
        FromCameras::BoundaryFound {
            capture: 17,
            request: 6,
        },
        FromCameras::Pulses(
            17,
            PulseReading {
                began: MonotonicNanos(81),
                ended: MonotonicNanos(82),
                count: Ok(65_535),
            },
        ),
        FromCameras::Pulses(
            17,
            PulseReading {
                began: MonotonicNanos(83),
                ended: MonotonicNanos(84),
                count: Err(error()),
            },
        ),
        FromCameras::Counters(
            17,
            CounterReport {
                at: MonotonicNanos(11),
                cameras: [(
                    CameraName::Camera1,
                    CameraCounters {
                        frames_lost: CounterReading::Value(12),
                        frames_corrupt: CounterReading::Overflowed,
                        pulses_out: CounterReading::unavailable("idle", Some(14)),
                        ..CameraCounters::unavailable("unreadable")
                    },
                )]
                .into(),
            },
        ),
        FromCameras::Input(
            17,
            vec![
                InputSample {
                    at: MonotonicNanos(13),
                    high: true,
                },
                InputSample {
                    at: MonotonicNanos(16),
                    high: false,
                },
            ],
        ),
        FromCameras::InputPaused {
            capture: 17,
            from: MonotonicNanos(14),
            to: MonotonicNanos(15),
        },
        FromCameras::InputFailed(17, error()),
        FromCameras::Fault(
            17,
            CaptureFault::Image {
                camera: CameraName::Camera3,
                image: failed(),
                others: BTreeMap::from([(CameraName::Camera4, failed())]),
            },
        ),
        FromCameras::Fault(17, CaptureFault::Other(error())),
        FromCameras::CleanedUp(report()),
        FromCameras::Found(Discovery {
            found: Ok(inventory()),
            released: Some(report()),
        }),
        FromCameras::Found(Discovery {
            found: Err(error()),
            released: None,
        }),
    ]
}

fn board() -> BoardFacts {
    BoardFacts {
        serial: "board".to_owned(),
        model: "synthetic board".to_owned(),
        applet: "synthetic applet".to_owned(),
        sdk_version: "1.2".to_owned(),
    }
}

fn inventory() -> Inventory {
    // Every number is another one, so that no two fields can be exchanged.
    let mut number = 300.0;
    let mut range = |step: Option<f64>| {
        number += 2.0;
        Ok(SettingRange {
            lowest: number,
            highest: number + 1.0,
            step,
            tolerance: number / 8.0,
        })
    };
    let state = CameraState {
        transfer_clock_hz: Ok(218),
        settings: CurrentSettings {
            offset_x: Ok(211),
            offset_y: Ok(212),
            width: Ok(213),
            height: Ok(214),
            pixel_format: Ok("format".to_owned()),
            exposure_time_us: Ok(215.0),
            gain_db: Ok(216.0),
            black_level: Ok(217.0),
            gamma: Err(CameraError::Failed("no gamma".to_owned())),
            reverse_horizontal: Ok(false),
            reverse_vertical: Ok(true),
            acquisition_frame_rate_enable: Err(CameraError::failed("no rate switch")),
        },
        pixel_formats: Ok(vec![PixelFormat::Mono8, PixelFormat::Mono12]),
        limits: Ok(CameraLimits {
            sensor_hz: 201.0,
            link_hz: 202.0,
            exposure_us: 203.0,
            readout_us: 204.0,
        }),
        ranges: SettingRanges {
            offset_x: range(Some(4.0)),
            offset_y: range(None),
            width: range(None),
            height: range(None),
            exposure_time_us: range(None),
            gain_db: range(None),
            black_level: range(None),
            gamma: range(None),
            frame_rate_hz: range(None),
            pulse_width_us: range(None),
        },
        trigger: TriggerRouting {
            area_trigger_mode: Ok("mode".to_owned()),
            link_trigger_source: Ok("source".to_owned()),
            trigger_state: Ok("state".to_owned()),
            pulse_width_us: Ok(205.0),
        },
    };
    let camera = |connector, state| FoundCamera {
        serial: format!("camera {connector}"),
        model: "synthetic".to_owned(),
        connector,
        channel: 7 + connector,
        link: Ok(format!("CXP6_X{connector}")),
        state,
    };
    let link = |lanes| PciLink {
        gigatransfers_per_s: 8.5,
        lanes,
    };
    Inventory {
        board: board(),
        front_reference_high: Ok(false),
        connection: Some(BoardConnection {
            current: link(4),
            highest: Some(link(16)),
        }),
        cameras: vec![
            camera(1, Ok(state)),
            camera(3, Err(CameraError::Failed("unreadable".to_owned()))),
        ],
    }
}

/// Reads all messages of `bytes`.
fn read_all<M: Wire>(bytes: &[u8]) -> Result<Vec<M>, ReadError> {
    let mut source = bytes;
    let mut reader = MessageReader::new();
    std::iter::from_fn(|| reader.read(&mut source).transpose()).collect()
}

fn encode_all<M: Wire>(messages: Vec<M>) -> Vec<u8> {
    let encoded = messages.into_iter().map(|message| encode(message).unwrap());
    encoded.flatten().collect()
}

#[test]
fn every_message_arrives_unchanged() {
    assert_eq!(
        read_all::<ToCameras>(&encode_all(to_cameras())).unwrap(),
        to_cameras()
    );
    assert_eq!(
        read_all::<FromCameras>(&encode_all(from_cameras())).unwrap(),
        from_cameras()
    );
}

/// The message that hands over a pool, without the random identifier of the pool.
fn pool_message() -> Vec<u8> {
    let region = ReadoutRegion::new(0, 0, 40, 20).unwrap();
    let shape = ImageShape::new(region, PixelFormat::Mono12).unwrap();
    let layout = SlotLayout::new(&[(CameraName::Camera2, shape)].into()).unwrap();
    let pool = ImagePool::allocate(layout, NonZeroU32::new(3).unwrap(), 1 << 30).unwrap();
    let (recorder, mut camera) = UnixStream::pair().unwrap();
    pool.send_to(&recorder).unwrap();
    drop(recorder);
    let mut bytes = Vec::new();
    camera.read_to_end(&mut bytes).unwrap();
    bytes.drain(8..24);
    bytes
}

/// If this fails, something that both programs have to agree on has changed. Raise
/// [`VERSION`], unless no release has the present one, and write the new numbers
/// here.
///
/// The structure covers what the examples leave out, such as a new request. The
/// examples cover how values are encoded.
#[test]
fn a_change_of_what_the_programs_agree_on_needs_a_new_version() {
    let structure = [
        Schema::of::<ToCameras>(),
        Schema::of::<FromCameras>(),
        format!("{:?}", Role::ALL.map(Role::argument)),
        format!(
            "{:?}",
            (0..=255)
                .filter_map(|code| Some((code, ExitReason::from_code(code)?)))
                .collect::<Vec<_>>()
        ),
    ]
    .concat();
    let examples = [
        encode_all(to_cameras()),
        encode_all(from_cameras()),
        pool_message(),
    ]
    .concat();
    // FNV-1a
    let fingerprint = |bytes: &[u8]| {
        bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, &byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        })
    };
    assert_eq!(
        (
            VERSION,
            fingerprint(structure.as_bytes()),
            fingerprint(&examples)
        ),
        (20, 9_433_065_142_272_993_286, 11_576_129_891_460_845_429),
        "{structure}"
    );
}

#[test]
fn a_message_that_is_cut_off_is_an_error_and_not_the_end() {
    for message in from_cameras() {
        let bytes = encode(message).unwrap();
        for length in 1..bytes.len() {
            let result = read_all::<FromCameras>(&bytes[..length]);
            assert!(matches!(result, Err(ReadError::CutOff)), "{result:?}");
        }
    }
    assert_eq!(read_all::<FromCameras>(&[]).unwrap(), []);
}

#[test]
fn a_claimed_size_is_refused_before_anything_is_reserved() {
    struct NothingFollows;
    impl Read for NothingFollows {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            panic!("the content of a message that is too long was requested")
        }
    }
    let length = (MAX_MESSAGE_BYTES as u32 + 1).to_le_bytes();
    let result = MessageReader::new().read::<ToCameras>(length.chain(NothingFollows));
    assert!(matches!(result, Err(ReadError::TooLong(_))), "{result:?}");

    // Four billion grants in a message of five bytes.
    let grants = [3, 0xff, 0xff, 0xff, 0xff];
    assert!(Input::new(&grants).whole::<ToCameras>().is_err());
}

#[test]
fn a_message_that_is_too_long_is_not_sent() {
    let grants = |count| ToCameras::Grants((0..count).map(|_| grant(7)).collect());
    let fitting = (MAX_MESSAGE_BYTES - 5) / Grant::BYTES;
    assert!(encode(grants(fitting)).is_ok());
    assert!(encode(grants(fitting + 1)).is_err());
}

#[test]
fn only_the_same_version_is_accepted() {
    let hello = Hello {
        version: VERSION,
        process_id: 0x0102_0304,
    };
    assert_eq!(Hello::from_bytes(&hello.into_bytes()), Ok(hello));
    // Written out, because later versions have to understand it.
    let later = b"CRCAMERA\xff\0\0\0\x04\x03\x02\x01";
    assert_eq!(Hello::from_bytes(later), Err(WrongHello::OtherVersion(255)));
    assert_eq!(
        Hello::from_bytes(b"/bin/sh: 1: not "),
        Err(WrongHello::NotThisProtocol)
    );
}

#[test]
fn a_vendor_text_fits_a_message_and_a_line() {
    let CameraError::Failed(text) = CameraError::failed("ä\u{1b}[2J\n".repeat(900)) else {
        panic!("another error");
    };
    assert!(text.len() <= 2000 && text.starts_with("ä [2J ä"));
}

#[test]
fn the_longest_reasons_of_all_counters_fit_a_message() {
    let reason = "ä\n".repeat(900);
    let counters = CameraCounters::unavailable(&reason);
    let CounterReading::Unavailable { reason, raw: None } = &counters.pulses_in else {
        panic!("another reading");
    };
    assert!(reason.len() <= 300 && reason.starts_with("ä ä "));
    let cameras = CameraName::ALL.into_iter();
    let report = CounterReport {
        at: MonotonicNanos(1),
        cameras: cameras.map(|name| (name, counters.clone())).collect(),
    };
    assert!(encode(FromCameras::Counters(17, report)).is_ok());
}

/// A recording is complete only if this is true, so each doubt has to count.
#[test]
fn only_two_equal_readings_without_waiting_images_are_settled() {
    let reading = |pulse_count, received, queued| BoundaryReading {
        pulse_count,
        cameras: BTreeMap::from([
            (
                CameraName::Camera1,
                Deliveries {
                    received: 8,
                    queued: Ok(0),
                },
            ),
            (CameraName::Camera2, Deliveries { received, queued }),
        ]),
    };
    let boundaries =
        |earlier, later, [is_complete, is_none_on_its_way]: [bool; 2]| QuietBoundaries {
            earlier,
            later,
            is_complete,
            is_none_on_its_way,
        };
    let settled = |earlier, later| boundaries(earlier, later, [true; 2]).settled();
    let twice = |reading: BoundaryReading| settled(Some(reading.clone()), reading);
    let error = || CameraError::Failed("unreadable".to_owned());

    let quiet = reading(Ok(40), 9, Ok(0));
    assert!(twice(quiet.clone()));
    assert!(!settled(None, quiet.clone()));
    for known in [[false, true], [true, false]] {
        assert!(!boundaries(Some(quiet.clone()), quiet.clone(), known).settled());
    }
    for later in [reading(Ok(41), 9, Ok(0)), reading(Ok(40), 10, Ok(0))] {
        assert!(!settled(Some(quiet.clone()), later));
    }
    // Equal readings are not enough.
    assert!(!twice(reading(Ok(40), 9, Ok(1))));
    assert!(!twice(reading(Ok(40), 9, Err(error()))));
    assert!(!twice(reading(Err(error()), 9, Ok(0))));
}

/// Changes a few bytes of a valid message, or takes any bytes.
fn disturbed(messages: Vec<Vec<u8>>) -> impl Strategy<Value = Vec<u8>> {
    let changes = prop::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 0..4);
    let changed = (prop::sample::select(messages), changes).prop_map(|(mut bytes, changes)| {
        for (at, value) in changes {
            let at = at.index(bytes.len());
            bytes[at] = value;
        }
        bytes
    });
    prop_oneof![4 => changed, 1 => prop::collection::vec(any::<u8>(), 0..200)]
}

/// Without the length in front.
fn contents<M: Wire>(messages: Vec<M>) -> Vec<Vec<u8>> {
    let encoded = messages.into_iter().map(|message| encode(message).unwrap());
    encoded.map(|bytes| bytes[4..].to_vec()).collect()
}

fn decodes_to_its_only_meaning<M: Wire>(bytes: &[u8]) -> Result<(), TestCaseError> {
    if let Ok(message) = Input::new(bytes).whole::<M>() {
        prop_assert_eq!(&encode(message).unwrap()[4..], bytes);
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 4000,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn any_bytes_give_one_message_or_an_error(
        to in disturbed(contents(to_cameras())),
        from in disturbed(contents(from_cameras())),
    ) {
        decodes_to_its_only_meaning::<ToCameras>(&to)?;
        decodes_to_its_only_meaning::<FromCameras>(&from)?;
    }

    #[test]
    fn any_stream_ends_with_messages_or_an_error(
        bytes in prop::collection::vec(any::<u8>(), 0..400),
        start in 0..20_usize,
    ) {
        // The first part leads the reader into the middle of valid messages.
        let valid = encode_all(from_cameras());
        let _ = read_all::<FromCameras>(&[&valid[start..], &bytes].concat());
        let _ = read_all::<ToCameras>(&bytes);
    }
}
