//! A camera process as the session sees it: what it was asked for, and what it sends when.
//!
//! All times are those of the bench.

use std::{
    collections::{BTreeMap, VecDeque},
    os::unix::net::UnixStream,
    time::Duration,
};

use cam_recorder_camera_protocol::{
    BoundaryReading, CameraCounters, CameraError, CaptureEnd, CaptureFault, CaptureStart,
    CounterReading, CounterReport, Deliveries, FailedImage, Frame, FrameFacts, ImageStatus,
    InputSample, LinkErrorRise, MonotonicNanos, PulseReading, QuietBoundaries, StartCapture,
    SwitchError, Switched,
};
use cam_recorder_camera_supervisor::{Event as CameraEvent, Group};
use cam_recorder_images::{CameraPool, ImagePool};
use cam_recorder_model::CameraName;

use crate::core::CameraOrder;

pub const MS: u64 = 1_000_000;
pub const PERIOD: u64 = 5 * MS;
/// From a pulse until the image has arrived in the memory of the computer.
const TRANSFER: u64 = 2_600_000;
/// The pulse counter of the board before the first pulse. It wraps at 65,536.
const COUNT_BEFORE: u64 = 65_500;
/// The clock of the board is another one.
const BOARD_CLOCK: u64 = 77_000 * MS;

/// Something that goes wrong. Pulses count from 1 for each start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trouble {
    /// The camera makes no image for a pulse, and nothing says so.
    Skip {
        camera: usize,
        pulse: u64,
    },
    /// The driver loses an image.
    Lose {
        camera: usize,
        pulse: u64,
    },
    /// The driver loses an image, but gives its number to the next one.
    LoseUnnumbered {
        camera: usize,
        pulse: u64,
    },
    Corrupt {
        camera: usize,
        pulse: u64,
    },
    /// The images of every camera for this pulse are damaged.
    CorruptAll {
        pulse: u64,
    },
    /// The camera makes no image from this pulse on.
    Silent {
        camera: usize,
        pulse: u64,
    },
    /// It answers every second pulse from this one on.
    HalfRate {
        camera: usize,
        pulse: u64,
    },
    /// An image arrives this many microseconds later.
    Late {
        camera: usize,
        pulse: u64,
        us: u64,
    },
    /// Camera-side diagnostics at the end of one acquisition.
    LinkErrors {
        camera: usize,
        count: u64,
    },
    /// A counter of the board rises, and no image tells of it.
    BoardLoss {
        camera: usize,
        ms: u64,
    },
    /// From then on the board gets no answer to a trigger, but every image comes.
    NoAnswers {
        camera: usize,
        ms: u64,
    },
    /// From then on the generator says that a camera did not respond, but every image comes.
    NoResponse {
        ms: u64,
    },
    /// The board gives no value for that counter in the reports of this time. From 0 on it
    /// never had one.
    Unreadable {
        camera: usize,
        ms: u64,
        until_ms: u64,
    },
    /// From then on no report has a value for that counter of every camera. They take turns.
    Alternating {
        ms: u64,
    },
    /// The recorder does nothing in this time, for example because the system stopped it. The
    /// camera process goes on, but leaves out the readings of the pulse counter.
    Away {
        ms: u64,
        until_ms: u64,
    },
    /// The front input is not read in this time after the start.
    NoInput {
        ms: u64,
        until_ms: u64,
    },
    /// The camera process copies the images of this pulse for so many microseconds longer.
    /// The next ones wait in the driver.
    SlowCopy {
        pulse: u64,
        us: u64,
    },
    /// The camera process does not say when it has sent the images from before a request.
    NoBoundary,
    NoPulseReadings {
        ms: u64,
    },
    /// Every message takes this long to reach the recorder.
    SlowMessages {
        ms: u64,
    },
    NoReports {
        ms: u64,
    },
    Dies {
        ms: u64,
    },
    RaiseFails,
    LowerFails,
    /// The counts of the end are not final.
    Unsettled,
    ImageInTransit,
    NoFinalPulseCount,
    /// They have one image of each camera less than came, which cannot be.
    ImageUncounted,
    /// Nobody can read at the end how many images the driver has lost.
    LossesUnknown,
    RefuseSecondStart,
    SlowSecondStart,
    /// The counts before the first pulse are not final, for so many starts.
    UnsettledStart {
        starts: u64,
    },
}

impl Trouble {
    /// When it can have an effect at the earliest, after the first pulse.
    pub fn begins(self) -> Option<u64> {
        Some(match self {
            Self::Skip { pulse, .. }
            | Self::Lose { pulse, .. }
            | Self::LoseUnnumbered { pulse, .. }
            | Self::Corrupt { pulse, .. }
            | Self::CorruptAll { pulse }
            | Self::Silent { pulse, .. }
            | Self::HalfRate { pulse, .. } => pulse * PERIOD - PERIOD,
            Self::Late { .. }
            | Self::LinkErrors { .. }
            | Self::RefuseSecondStart
            | Self::SlowSecondStart
            | Self::UnsettledStart { .. }
            | Self::NoInput { .. }
            | Self::SlowCopy { .. }
            | Self::SlowMessages { .. }
            | Self::Away { .. }
            | Self::NoResponse { .. }
            | Self::RaiseFails
            | Self::LowerFails
            | Self::NoBoundary => return None,
            Self::BoardLoss { ms, .. }
            | Self::Alternating { ms }
            | Self::Unreadable { ms, .. }
            | Self::NoAnswers { ms, .. }
            | Self::NoPulseReadings { ms }
            | Self::NoReports { ms }
            | Self::Dies { ms } => ms * MS,
            // It only concerns what was not proven before.
            Self::Unsettled
            | Self::ImageInTransit
            | Self::NoFinalPulseCount
            | Self::ImageUncounted
            | Self::LossesUnknown => return None,
        })
    }
}

/// The bytes of an image. It begins with its camera and pulse.
pub fn picture(acquisition: u64, camera: CameraName, pulse: u64, bytes: usize) -> Vec<u8> {
    let head = [camera as u8]
        .into_iter()
        .chain(pulse.to_le_bytes())
        .chain(acquisition.to_le_bytes());
    let rest = (17..bytes as u64).map(|at| (pulse * 31 + at * 7 + camera as u64 * 101) as u8);
    head.chain(rest).collect()
}

/// The transfer time on the board clock, which keeps running across acquisitions.
pub fn transfer_time(first_pulse: u64, camera: usize, pulse: u64) -> u64 {
    let jitter = (pulse * 7919 + camera as u64 * 104_729) % 20_000;
    BOARD_CLOCK + first_pulse + (pulse - 1) * PERIOD + TRANSFER + jitter
}

/// How long the camera process waited for an image.
pub fn waited(camera: usize, pulse: u64) -> Duration {
    Duration::from_nanos(10_000 * camera as u64 + pulse)
}

struct Image {
    pulse: u64,
    number: u64,
    missing_before: u64,
    lost: u64,
    is_corrupt: bool,
    transferred: u64,
    received: u64,
}

struct Running {
    first_pulse: u64,
    /// Pulses that the images were made for.
    made: u64,
    images: Vec<VecDeque<Image>>,
    /// Of each camera: the last number, the images that the driver lost, those that were sent.
    numbers: Vec<u64>,
    lost: Vec<u64>,
    /// The lost images that the newest image has told of.
    told: Vec<u64>,
    sent: Vec<u64>,
    next_reading: u64,
    next_report: u64,
    reports: usize,
    /// Of the front input, if it is watched.
    next_input: Option<u64>,
    is_started: bool,
    has_fault: bool,
    /// When the images of the group before were copied.
    copied: u64,
    /// The newest request that is waiting for the driver to drain.
    boundary: Option<u64>,
    /// When the pulses were stopped.
    stopped: Option<u64>,
}

impl Running {
    /// When each group was complete that was not sent yet.
    fn complete_groups(&self) -> impl Iterator<Item = u64> {
        let count = self.images.iter().map(VecDeque::len).min().unwrap_or(0);
        (0..count).map(|index| {
            let images = self.images.iter().map(|images| images[index].received);
            images.max().unwrap_or(0)
        })
    }
}

pub struct Cameras {
    pub acquisition: u64,
    names: Vec<CameraName>,
    pub pool: ImagePool,
    side: CameraPool,
    troubles: Vec<Trouble>,
    report_every: u64,
    group_limit: u64,
    reading_interval: u64,
    running: Option<Running>,
    pub starts: u64,
    /// The pulse of the first camera's image in each group that was sent, and when the last
    /// image of the group was received.
    pub groups: Vec<(u64, u64)>,
    /// How many of them are from before the last start.
    pub first_group: usize,
    /// The first pulse of the last start.
    pub origin: Option<u64>,
    pulse_low_at: Option<u64>,
    /// Until then everything has happened.
    advanced: u64,
    messages: VecDeque<(u64, CameraEvent)>,
    pub is_dead: bool,
}

impl Cameras {
    pub fn new(
        acquisition: u64,
        names: Vec<CameraName>,
        pool: ImagePool,
        troubles: Vec<Trouble>,
        report_every: u64,
    ) -> Self {
        let (recorder, camera) = UnixStream::pair().unwrap();
        pool.send_to(&recorder).unwrap();
        Self {
            acquisition,
            side: CameraPool::receive_from(&camera).unwrap(),
            names,
            pool,
            troubles,
            report_every,
            group_limit: 0,
            reading_interval: 0,
            running: None,
            starts: 0,
            groups: Vec::new(),
            first_group: 0,
            origin: None,
            pulse_low_at: None,
            advanced: 0,
            messages: VecDeque::new(),
            is_dead: false,
        }
    }

    /// Simulate a fresh process, including its side of the pool handover.
    /// Faults scheduled by start number span the whole tuning operation.
    pub fn replace_for_tuning(&mut self, pool: ImagePool) {
        assert!(self.running.is_none());
        assert_ne!(self.pool.id(), pool.id());
        let starts = self.starts;
        *self = Self::new(
            self.acquisition,
            self.names.clone(),
            pool,
            self.troubles.clone(),
            self.report_every,
        );
        self.starts = starts;
    }

    /// When the recorder goes on, if it does nothing at this time.
    pub fn back(&self, at: u64) -> Option<u64> {
        let origin = self.origin?;
        self.troubles.iter().find_map(|trouble| match trouble {
            Trouble::Away { ms, until_ms } => {
                let until = origin + until_ms * MS;
                (origin + ms * MS..until).contains(&at).then_some(until)
            }
            _ => None,
        })
    }

    fn send(&mut self, at: u64, mut event: CameraEvent) {
        let delay = self.troubles.iter().find_map(|trouble| match trouble {
            Trouble::SlowMessages { ms } => Some(ms * MS),
            _ => None,
        });
        let at = self.back(at).unwrap_or(at) + delay.unwrap_or(0);
        // The messages stay in their order.
        let last = self.messages.back().map_or(0, |(at, _)| *at);
        let arrived = at.max(last);
        if let CameraEvent::Group(group) = &mut event {
            group.arrived = MonotonicNanos(arrived);
        }
        self.messages.push_back((arrived, event));
    }

    /// What has arrived until now, one after the other.
    pub fn next(&mut self, now: u64) -> Option<CameraEvent> {
        self.messages
            .pop_front_if(|(at, _)| *at <= now)
            .map(|(_, event)| event)
    }

    pub fn has_message(&self, now: u64) -> bool {
        self.messages.front().is_some_and(|(at, _)| *at <= now)
    }

    pub fn order(&mut self, order: CameraOrder, now: u64) -> Result<(), String> {
        if self.is_dead {
            return Err("the camera process has ended".into());
        }
        match order {
            CameraOrder::Start(start) => self.start(start, now),
            CameraOrder::Stop(_) => {
                if self.running.take_if(|run| now < run.first_pulse).is_some() {
                    // The counter thread finishes before the Start refusal.
                    self.send_report(now, None);
                    let error =
                        CameraError::NotPossibleNow("stopped before the first pulse".into());
                    self.send(now, CameraEvent::Started(Err(error)));
                }
                let Some(running) = self.running.as_mut() else {
                    // The start failed before the stop reached the camera process.
                    assert!(
                        self.messages
                            .iter()
                            .any(|(_, event)| matches!(event, CameraEvent::Started(Err(_)))),
                        "nothing to stop"
                    );
                    let error = CameraError::NotPossibleNow("no capture is running".into());
                    self.send(now, CameraEvent::Stopped(Err(error)));
                    return Ok(());
                };
                assert!(running.stopped.is_none(), "stopped twice");
                running.stopped = Some(now + MS / 10);
            }
            CameraOrder::RaiseAcknowledgement(length) => {
                assert!(self.pulse_low_at.is_none(), "the output is still high");
                let times = Switched {
                    started: MonotonicNanos(now + 10_000),
                    completed: MonotonicNanos(now + 20_000),
                };
                let result = if self.troubles.contains(&Trouble::RaiseFails) {
                    Err(SwitchError {
                        error: CameraError::failed("cannot raise"),
                        timing: Some(times),
                    })
                } else {
                    Ok(times)
                };
                self.send(now + 30_000, CameraEvent::AcknowledgementRaised(result));
                self.pulse_low_at =
                    Some(times.completed.0.saturating_add(length.as_nanos() as u64));
            }
            CameraOrder::FindBoundary(request) => {
                if let Some(running) = &mut self.running {
                    running.boundary = Some(request);
                }
            }
            CameraOrder::LowerAcknowledgement => {
                self.pulse_low_at = self.pulse_low_at.map(|at| at.min(now + 50_000));
            }
        }
        Ok(())
    }

    fn start(&mut self, start: StartCapture, now: u64) {
        assert!(self.running.is_none(), "started twice");
        self.group_limit = start.group_limit.as_nanos() as u64;
        self.reading_interval = start.pulse_reading_interval.as_nanos() as u64;
        let count = self.names.len();
        let slow = self.starts == 1 && self.troubles.contains(&Trouble::SlowSecondStart);
        let first_pulse = now + if slow { 380 } else { 12 } * MS;
        self.origin = Some(first_pulse);
        self.first_group = self.groups.len();
        self.starts += 1;
        // A slow baseline can be cancelled before the first reading.
        if !slow {
            self.send_report(now + MS, None);
        }
        if self.starts == 2 && self.troubles.contains(&Trouble::RefuseSecondStart) {
            self.send(
                first_pulse,
                CameraEvent::Started(Err(CameraError::failed("refused restart"))),
            );
            return;
        }
        if self.troubles.iter().any(|trouble| {
            matches!(trouble, Trouble::UnsettledStart { starts } if self.starts <= *starts)
        }) {
            self.send(first_pulse, CameraEvent::Started(Err(CameraError::UnsettledBaseline)));
            return;
        }
        self.running = Some(Running {
            first_pulse,
            made: 0,
            images: (0..count).map(|_| VecDeque::new()).collect(),
            numbers: vec![0; count],
            lost: vec![0; count],
            told: vec![0; count],
            sent: vec![0; count],
            next_reading: first_pulse + MS,
            next_report: now + self.report_every,
            reports: 0,
            next_input: start.watch_front_input.then_some(now + 2 * MS),
            is_started: false,
            has_fault: false,
            copied: 0,
            boundary: None,
            stopped: None,
        });
    }

    /// Everything that happens until `now`.
    pub fn advance(&mut self, now: u64) {
        if self.is_dead {
            return;
        }
        let dies = self.troubles.iter().find_map(|trouble| match trouble {
            Trouble::Dies { ms } => Some(self.origin? + ms * MS),
            _ => None,
        });
        let until = dies.map_or(now, |dies| dies.min(now));
        // In steps, so that the messages are in the order of their times.
        let first = until.saturating_sub(100 * MS);
        let mut at = if self.advanced > 0 {
            self.advanced
        } else {
            first
        };
        self.advanced = until.max(at);
        while at < until {
            at = (at + MS / 5).min(until);
            self.step(at);
        }
        self.is_dead = dies.is_some_and(|dies| dies <= now);
    }

    fn step(&mut self, now: u64) {
        if let Some(at) = self.pulse_low_at.take_if(|at| *at <= now) {
            let times = Switched {
                started: MonotonicNanos(at),
                completed: MonotonicNanos(at + 5_000),
            };
            let result = if self.troubles.contains(&Trouble::LowerFails) {
                Err(SwitchError {
                    error: CameraError::failed("cannot lower"),
                    timing: Some(times),
                })
            } else {
                Ok(times)
            };
            self.send(at + 10_000, CameraEvent::AcknowledgementLowered(result));
        }
        let Some(mut running) = self.running.take() else {
            return;
        };
        self.make_images(&mut running, now);
        self.send_groups(&mut running, now);
        self.answer_boundary(&mut running, now);
        self.read_counters(&mut running, now);
        self.read_input(&mut running, now);
        if !self.end(&mut running, now) {
            self.running = Some(running);
        }
    }

    fn make_images(&self, running: &mut Running, now: u64) {
        loop {
            let pulse = running.made + 1;
            let begins = running.first_pulse + running.made * PERIOD;
            if begins > running.stopped.unwrap_or(u64::MAX).min(now) {
                return;
            }
            running.made = pulse;
            for camera in 0..self.names.len() {
                let of = |trouble: &&Trouble| match **trouble {
                    Trouble::Skip {
                        camera: c,
                        pulse: p,
                    }
                    | Trouble::Lose {
                        camera: c,
                        pulse: p,
                    }
                    | Trouble::LoseUnnumbered {
                        camera: c,
                        pulse: p,
                    }
                    | Trouble::Corrupt {
                        camera: c,
                        pulse: p,
                    }
                    | Trouble::Late {
                        camera: c,
                        pulse: p,
                        ..
                    } => (c, p) == (camera, pulse),
                    Trouble::CorruptAll { pulse: p } => p == pulse,
                    Trouble::Silent {
                        camera: c,
                        pulse: p,
                    } => c == camera && p <= pulse,
                    Trouble::HalfRate {
                        camera: c,
                        pulse: p,
                    } => c == camera && p <= pulse && (pulse - p).is_multiple_of(2),
                    _ => false,
                };
                let (mut is_corrupt, mut late, mut is_lost, mut is_made) = (false, 0, false, true);
                for trouble in self.troubles.iter().filter(of) {
                    match *trouble {
                        Trouble::Lose { .. } => is_lost = true,
                        Trouble::LoseUnnumbered { .. } => {
                            is_made = false;
                            running.lost[camera] += 1;
                            running.told[camera] += 1;
                        }
                        Trouble::Corrupt { .. } | Trouble::CorruptAll { .. } => is_corrupt = true,
                        Trouble::Late { us, .. } => late = us * 1000,
                        _ => is_made = false,
                    }
                }
                if !is_made {
                    continue;
                }
                running.numbers[camera] += 1;
                if is_lost {
                    running.lost[camera] += 1;
                    continue;
                }
                let queue = &mut running.images[camera];
                let transferred = transfer_time(running.first_pulse, camera, pulse);
                // One after the other, also after a late one.
                let before = queue.back().map_or(0, |image| image.received + 1000);
                let number = running.numbers[camera];
                let told = std::mem::replace(&mut running.told[camera], running.lost[camera]);
                queue.push_back(Image {
                    pulse,
                    number,
                    missing_before: running.lost[camera] - told,
                    lost: running.lost[camera],
                    is_corrupt,
                    transferred,
                    received: (transferred - BOARD_CLOCK + 50_000 + late).max(before),
                });
            }
        }
    }

    fn send_groups(&mut self, running: &mut Running, now: u64) {
        while !running.has_fault {
            let first = running.images.iter().map(VecDeque::front);
            let received = first.map(|image| image.map(|image| image.received));
            let received: Vec<_> = received.collect();
            let Some(complete) = received.iter().copied().collect::<Option<Vec<_>>>() else {
                let oldest = received.iter().flatten().min();
                // Nobody waits for the others of the last pulses.
                if running.stopped.is_none()
                    && let Some(oldest) = oldest
                    && oldest + self.group_limit < now
                {
                    running.has_fault = true;
                    let error = CameraError::failed("no image came in time");
                    self.start_answered(running, now);
                    self.send(now, CameraEvent::Fault(CaptureFault::Other(error)));
                }
                return;
            };
            let pulse = running.images[0].front().map_or(0, |image| image.pulse);
            let slow = self.troubles.iter().find_map(|trouble| match trouble {
                Trouble::SlowCopy { pulse: of, us } if *of == pulse => Some(us * 1000),
                _ => None,
            });
            let begins = complete.into_iter().max().unwrap().max(running.copied);
            let at = begins + 100_000 + slow.unwrap_or(0);
            if at > now {
                return;
            }
            running.copied = at;
            self.send_group(running, at);
        }
    }

    fn answer_boundary(&mut self, running: &mut Running, now: u64) {
        let is_silent = running.has_fault || self.troubles.contains(&Trouble::NoBoundary);
        if !is_silent
            && let Some(request) = running.boundary
            && !running.complete_groups().any(|received| received <= now)
        {
            running.boundary = None;
            self.send(now, CameraEvent::BoundaryFound { request });
        }
    }

    /// Whether a group whose images were all received by then was not sent yet.
    pub fn keeps_group_from(&self, time: u64) -> bool {
        let running = self.running.iter();
        let mut kept = running.flat_map(Running::complete_groups);
        kept.any(|received| received <= time)
    }

    fn start_answered(&mut self, running: &mut Running, at: u64) {
        if !std::mem::replace(&mut running.is_started, true) {
            let start = CaptureStart {
                boundaries: self.boundaries(COUNT_BEFORE, &vec![0; self.names.len()], true),
                has_first_images: true,
            };
            self.send(at, CameraEvent::Started(Ok(start)));
        }
    }

    /// The oldest image of each camera that has one.
    fn send_group(&mut self, running: &mut Running, at: u64) {
        self.side.add_grant(self.pool.grant().unwrap()).unwrap();
        let slot = self.side.begin().unwrap();
        let mut frames = BTreeMap::new();
        let mut damaged = BTreeMap::new();
        let mut received = 0;
        for (camera, &name) in self.names.iter().enumerate() {
            let Some(image) = running.images[camera].pop_front() else {
                frames.insert(name, Frame::Missing);
                continue;
            };
            running.sent[camera] += 1;
            received = received.max(image.received);
            if camera == 0 {
                self.groups.push((image.pulse, 0));
            }
            frames.insert(
                name,
                if image.is_corrupt {
                    let failed = FailedImage {
                        number: Some(image.number),
                        status: ImageStatus::Corrupt,
                        error_code: None,
                        error: CameraError::failed("synthetic damage"),
                    };
                    damaged.insert(name, failed.clone());
                    Frame::Failed(failed)
                } else {
                    let place = slot.images().find(|place| place.camera() == name).unwrap();
                    let bytes = picture(self.acquisition, name, image.pulse, place.shape().bytes());
                    place.fill(&bytes).unwrap();
                    Frame::Delivered(FrameFacts {
                        number: image.number,
                        transferred_ns: image.transferred,
                        received: MonotonicNanos(image.received),
                        waited: waited(camera, image.pulse),
                        missing_before: image.missing_before,
                        lost: image.lost,
                    })
                },
            );
        }
        self.groups.last_mut().unwrap().1 = received;
        let is_sent = damaged.len() < frames.len();
        let fault = damaged.pop_first();
        let fault = fault.map(|(camera, image)| CaptureFault::Image {
            camera,
            image,
            others: damaged,
        });
        if let Some(fault) = fault.clone().filter(|_| !is_sent) {
            // Without a good image there is no group, only the fault.
            drop(slot);
            self.groups.pop();
            running.has_fault = true;
            self.start_answered(running, at);
            self.send(at, CameraEvent::Fault(fault));
            return;
        }
        let images = self.pool.accept(slot.finish()).unwrap();
        let finished = MonotonicNanos(at);
        // The answer to the start waits for the first images, and either can come first.
        if self.report_every.is_multiple_of(2) {
            self.start_answered(running, at);
        }
        self.send(
            at,
            CameraEvent::Group(Group {
                images,
                frames,
                slot_ns: 0,
                copy_ns: 0,
                finished,
                arrived: finished,
            }),
        );
        self.start_answered(running, at);
        if let Some(fault) = fault {
            running.has_fault = true;
            self.send(at, CameraEvent::Fault(fault));
        }
    }

    fn read_counters(&mut self, running: &mut Running, now: u64) {
        let mut no_readings = u64::MAX;
        let mut no_reports = u64::MAX;
        for trouble in &self.troubles {
            match trouble {
                Trouble::NoPulseReadings { ms } => {
                    no_readings = no_readings.min(running.first_pulse + ms * MS);
                }
                Trouble::NoReports { ms } => {
                    no_reports = no_reports.min(running.first_pulse + ms * MS);
                }
                _ => {}
            }
        }
        if running.stopped.is_none() && running.next_reading <= now {
            let began = running.next_reading;
            running.next_reading += self.reading_interval;
            if began < no_readings && self.back(began).is_none() {
                let pulses = (began - running.first_pulse) / PERIOD + 1;
                let reading = PulseReading {
                    began: MonotonicNanos(began),
                    ended: MonotonicNanos(began + 8_000),
                    count: Ok((COUNT_BEFORE + pulses) % 65_536),
                };
                self.send(began + 20_000, CameraEvent::Pulses(reading));
            }
        }
        if running.next_report <= now {
            let at = running.next_report;
            running.next_report += self.report_every;
            running.reports += 1;
            if at < no_reports {
                self.send_report(at, Some(running.reports));
            }
        }
    }

    fn read_input(&mut self, running: &mut Running, now: u64) {
        let is_over = running.stopped.is_some() || running.has_fault;
        while let Some(at) = running.next_input.filter(|at| *at <= now && !is_over) {
            running.next_input = Some(at + MS);
            let since = (at + 12 * MS).saturating_sub(running.first_pulse);
            let is_silent = self.troubles.iter().any(|trouble| {
                matches!(trouble, Trouble::NoInput { ms, until_ms }
                    if (ms * MS..until_ms * MS).contains(&since))
            });
            if !is_silent {
                let sample = InputSample {
                    at: MonotonicNanos(at),
                    high: false,
                };
                self.send(at, CameraEvent::Input(vec![sample]));
            }
        }
    }

    /// `turn` counts the reports while pulses come.
    fn send_report(&mut self, at: u64, turn: Option<usize>) {
        let origin = self.origin.unwrap_or(u64::MAX);
        let cameras = self.names.iter().enumerate().map(|(camera, &name)| {
            let losses = self.troubles.iter().filter(|trouble| {
                matches!(trouble, Trouble::BoardLoss { camera: of, ms }
                    if *of == camera && origin.saturating_add(ms * MS) <= at)
            });
            let mut counters = counters(losses.count() as u64, camera == 0);
            let is_unreadable = self.troubles.iter().any(|trouble| {
                matches!(trouble, Trouble::Unreadable { camera: of, ms, until_ms }
                    if *of == camera
                        && (*ms == 0 || origin.saturating_add(ms * MS) <= at)
                        && at < origin.saturating_add(until_ms.saturating_mul(MS)))
                    || matches!(trouble, Trouble::Alternating { ms }
                        if origin.saturating_add(ms * MS) <= at
                            && turn.is_some_and(|turn| turn % self.names.len() == camera))
            });
            let without_answers = self.troubles.iter().any(|trouble| {
                matches!(trouble, Trouble::NoAnswers { camera: of, ms }
                    if *of == camera && origin + ms * MS <= at)
            });
            counters.trigger_acks_missing = CounterReading::Value(without_answers.into());
            let without_response = self.troubles.iter().any(|trouble| {
                matches!(trouble, Trouble::NoResponse { ms }
                    if camera == 0 && origin.saturating_add(ms * MS) <= at)
            });
            if without_response {
                counters.missing_response = CounterReading::Value(1);
            }
            if is_unreadable {
                let unavailable = CounterReading::unavailable("a synthetic failure", None);
                counters.packet_buffer_overflows = unavailable;
            }
            (name, counters)
        });
        let report = CounterReport {
            at: MonotonicNanos(at),
            cameras: cameras.collect(),
        };
        self.send(at + 200_000, CameraEvent::Counters(report));
    }

    fn boundaries(&self, pulses: u64, received: &[u64], is_complete: bool) -> QuietBoundaries {
        let counts = received.iter().map(|&received| Deliveries {
            received,
            queued: Ok(0),
        });
        let reading = BoundaryReading {
            pulse_count: Ok(pulses % 65_536),
            cameras: self.names.iter().copied().zip(counts).collect(),
        };
        QuietBoundaries {
            earlier: Some(reading.clone()),
            later: reading,
            is_complete,
            is_none_on_its_way: true,
        }
    }

    /// Whether the capture is over.
    fn end(&mut self, running: &mut Running, now: u64) -> bool {
        let Some(stopped) = running.stopped else {
            return false;
        };
        let is_answered = |camera: usize| running.numbers[camera] == running.made;
        let wait = if (0..self.names.len()).all(is_answered) {
            2 * PERIOD
        } else {
            QuietBoundaries::LATEST_IMAGE.as_nanos() as u64
        };
        let mut images = running.images.iter().flatten();
        let is_all_here = images.all(|image| image.received <= now);
        if now < stopped + wait || !is_all_here {
            return false;
        }
        while !running.has_fault && running.images.iter().any(|images| !images.is_empty()) {
            self.send_group(running, now);
        }
        self.start_answered(running, now);
        self.send_report(now, None);
        // After a fault, images are left that nobody has sent.
        let is_complete = running.images.iter().all(VecDeque::is_empty)
            && !self.troubles.contains(&Trouble::Unsettled);
        let missing = u64::from(self.troubles.contains(&Trouble::ImageUncounted));
        let counted: Vec<u64> = running.sent.iter().map(|sent| sent - missing).collect();
        let mut boundaries = self.boundaries(COUNT_BEFORE + running.made, &counted, is_complete);
        if self.troubles.contains(&Trouble::ImageInTransit) {
            boundaries.is_none_on_its_way = false;
        }
        if self.troubles.contains(&Trouble::NoFinalPulseCount) {
            boundaries.later.pulse_count = Err(CameraError::Failed("no final pulse count".into()));
        }
        let is_known = !self.troubles.contains(&Trouble::LossesUnknown);
        let unknown = || CameraError::Failed("a synthetic refusal".into());
        let lost = running.lost.iter();
        let lost = lost.map(|&lost| is_known.then_some(lost).ok_or_else(unknown));
        let end = CaptureEnd {
            triggers_stopped: Ok(()),
            boundaries,
            lost: self.names.iter().copied().zip(lost).collect(),
            has_last_counters: true,
            acquisition_stopped: Ok(()),
        };
        self.send(now + 300_000, CameraEvent::Stopped(Ok(Box::new(end))));
        let mut errors = BTreeMap::new();
        for &trouble in &self.troubles {
            if let Trouble::LinkErrors { camera, count } = trouble {
                let rises = vec![
                    LinkErrorRise {
                        counter: "Crc".into(),
                        errors: Ok(count),
                    },
                    LinkErrorRise {
                        counter: "Unavailable".into(),
                        errors: Err(unknown()),
                    },
                    LinkErrorRise {
                        counter: "TooLarge".into(),
                        errors: Ok(u64::MAX),
                    },
                ];
                errors.insert(self.names[camera], Ok(rises));
            }
        }
        self.send(now + 300_000, CameraEvent::LinkErrors(errors));
        true
    }
}

fn counters(lost: u64, is_generator: bool) -> CameraCounters {
    let none = CounterReading::Value(0);
    let of_generator = if is_generator {
        none.clone()
    } else {
        none.clone().of_idle_generator()
    };
    CameraCounters {
        packet_buffer_overflows: CounterReading::Value(lost),
        frames_lost: none.clone(),
        frames_corrupt: none.clone(),
        trigger_acks_missing: none.clone(),
        triggers_skipped: none.clone(),
        errors_corrected: none.clone(),
        errors_uncorrected: none.clone(),
        crc_errors: none.clone(),
        period_limit_exceeded: none.clone(),
        pulses_in: none,
        pulses_out: of_generator.clone(),
        missed_triggers: of_generator.clone(),
        missing_response: of_generator,
    }
}
