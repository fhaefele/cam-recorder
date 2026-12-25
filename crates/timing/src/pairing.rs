use crate::{CameraTiming, FrameRate, TransferOffsets};

/// One part in this many of a period is the largest difference between the
/// applied and the actual rate that is followed, 200 ppm.
const CLOCK_TOLERANCE: i64 = 5000;

/// One frame as the driver delivered it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Delivery {
    /// Counts the deliveries of this camera. It does not reveal skipped pulses.
    pub number: u64,
    /// End of the transfer in ns. Drivers report an unavailable time as 0,
    /// which is treated like `None`.
    pub timestamp_ns: Option<u64>,
}

/// A frame at least half a period behind its group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LateFrame {
    pub camera: usize,
    pub lag_ns: i64,
}

/// What is known after a group without a fault.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupStatus {
    /// Position of the group since the start, from 0.
    pub group: u64,
    /// See [`PairingMonitor::confirmed_groups`].
    pub confirmed_groups: u64,
    /// Frames that the next group has to explain as a delay.
    pub late: Vec<LateFrame>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PairingFaultCause {
    /// These cameras delivered frames of another pulse than their group.
    DifferentFrameTriggers {
        cameras: Vec<usize>,
    },
    /// All cameras moved by the same number of pulses, or a frame is late and
    /// the group is not complete enough to tell why.
    UnexplainedInterval,
    MissingTimestamp {
        cameras: Vec<usize>,
    },
    /// The transfer clock did not advance between two frames of a camera.
    ClockWentBack {
        cameras: Vec<usize>,
    },
    /// The driver itself reports lost or repeated deliveries.
    DeliveryNumber {
        cameras: Vec<usize>,
    },
    MissingCamera {
        cameras: Vec<usize>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameEvidence {
    pub delivery: Option<Delivery>,
    /// Delivery number of the previous frame of the same camera.
    pub previous_number: Option<u64>,
    /// Time since the previous frame of the same camera.
    pub interval_ns: Option<i64>,
    /// Distance from the expected transfer time. Positive is late.
    pub lag_ns: Option<i64>,
    /// The frame is known to belong to the pulse of its group. `false` also
    /// covers frames about which nothing is known.
    pub on_time: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupEvidence {
    pub group: u64,
    /// One entry per camera.
    pub frames: Vec<FrameEvidence>,
}

/// The end of trustworthy pairing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairingFault {
    pub cause: PairingFaultCause,
    pub period_ns: i64,
    /// Every group that was received but not confirmed, oldest first. There are
    /// one or two. All groups before the first one are confirmed.
    pub groups: Vec<GroupEvidence>,
}

impl PairingFault {
    /// First group that must not be part of a valid recording.
    pub fn first_group(&self) -> u64 {
        self.groups[0].group
    }

    /// Fault code of the session event. A camera that delivers nothing before the
    /// capture deadline is an acquisition error, from which a session recovers.
    pub const fn kind(&self) -> &'static str {
        match self.cause {
            PairingFaultCause::DifferentFrameTriggers { .. }
            | PairingFaultCause::UnexplainedInterval
            | PairingFaultCause::MissingTimestamp { .. }
            | PairingFaultCause::ClockWentBack { .. } => "frame-trigger-correspondence",
            PairingFaultCause::DeliveryNumber { .. } => "delivery-id-discontinuity",
            PairingFaultCause::MissingCamera { .. } => "acquisition-error",
        }
    }

    /// Reason for the operator. `names` holds one name per camera.
    pub fn reason<S: AsRef<str>>(&self, names: &[S]) -> String {
        let list = |cameras: &[usize]| {
            let cameras: Vec<&str> = cameras.iter().map(|&c| names[c].as_ref()).collect();
            cameras.join(", ")
        };
        let unverifiable = |problem: &str, cameras: &[usize]| {
            format!(
                "imaWorx cannot verify Frame Trigger correspondence: {problem} for {}",
                list(cameras)
            )
        };
        let fixed = match &self.cause {
            PairingFaultCause::MissingTimestamp { cameras } => {
                return unverifiable("missing FG timestamp", cameras);
            }
            PairingFaultCause::ClockWentBack { cameras } => {
                return unverifiable("FG timestamp did not advance", cameras);
            }
            PairingFaultCause::MissingCamera { cameras } => {
                return format!(
                    "no frame before the capture deadline from {}",
                    list(cameras)
                );
            }
            PairingFaultCause::DifferentFrameTriggers { .. } => {
                "imaWorx deliveries span different Frame Triggers"
            }
            PairingFaultCause::UnexplainedInterval => {
                "imaWorx deliveries contain an unexplained Frame Trigger interval"
            }
            PairingFaultCause::DeliveryNumber { .. } => "delivery identifier is not consecutive",
        };
        fixed.to_owned()
    }
}

/// Follows the groups between a start and a stop of the pulses and finds the
/// first one whose frames do not all belong to the same pulse.
///
/// Create a new monitor whenever pulses start again. It stays at its first
/// fault.
///
/// # Rule
///
/// The monitor keeps the time at which the frames of a group should have been
/// transferred. That time advances by one period per group. It moves back at
/// once when a frame arrives earlier, because transfers are delayed and never
/// hurried, and it moves forward by at most 200 ppm of a period per group to
/// follow a generator that runs slightly slow. The *lag* of a frame is its
/// distance from this time after the expected offset of its camera has been
/// subtracted.
///
/// A camera that skips a pulse is behind by a whole period in that group and in
/// every later one. A delayed transfer is behind once. So a frame that is at
/// least half a period behind is *late*, one late frame is tolerated, and a
/// camera that is late in two consecutive groups is a fault. All cameras are
/// measured against the same time and not against each other, so skips of
/// several cameras cannot hide one another.
///
/// One frame on time proves that its camera skipped nothing before it. Hence:
///
/// - A group in which every camera is on time is confirmed immediately, with
///   all earlier groups. No later group is needed.
/// - A group with a late frame needs exactly one later group, which confirms it
///   or reports the fault.
/// - The first group after a start also needs exactly one later group, because
///   a single and possibly delayed group does not establish the expected time.
///
/// # Bound
///
/// Let every frame deviate from its pulse by between `-a` and `+b`, except
/// isolated frames that are later than `b` and are followed by one that is not.
/// Let the generator differ from the applied rate by at most the tolerance `s`.
///
/// The expected time is never earlier than the true time by more than `a`. It
/// is never later by more than `b + 4s`: at most two groups pass since a frame
/// within `b` corrected it, and in each it can gain `s` by moving forward and
/// `s` by a generator that runs fast. Therefore
///
/// - a frame within the bounds lags by at most `a + b`, and
/// - a frame after a skipped pulse lags by at least one period minus
///   `a + b + 4s`.
///
/// Both fall on the correct side of half a period when `a + b` is below half a
/// period minus `4s`, which is [`jitter_bound_ns`](Self::jitter_bound_ns). Up
/// to that spread jitter is never reported, and a skipped pulse is always
/// reported before its group can be confirmed. At 200 Hz the bound is 2.496 ms.
/// Two cameras on real hardware stayed within 0.4 ms.
///
/// The argument needs one camera that skipped nothing in the first two groups.
/// A pulse that all cameras miss there cannot be seen in timestamps, and
/// neither can a delay of a whole period that coincides with several skips. The
/// [pulse audit](crate::PulseAudit) covers both.
pub struct PairingMonitor {
    offsets: TransferOffsets,
    period_ns: i64,
    received: u64,
    confirmed: u64,
    previous: Option<Group>,
    fault: Option<PairingFault>,
}

impl PairingMonitor {
    /// # Panics
    ///
    /// If `cameras` is empty.
    pub fn new(rate: FrameRate, cameras: &[CameraTiming]) -> Self {
        assert!(
            !cameras.is_empty(),
            "a camera group has at least one camera"
        );
        Self {
            offsets: TransferOffsets::new(cameras),
            period_ns: rate.period_ns(),
            received: 0,
            confirmed: 0,
            previous: None,
            fault: None,
        }
    }

    /// Spread of the transfer times, from the earliest to the latest deviation,
    /// below which every skip is found and no jitter is reported.
    pub const fn jitter_bound_ns(rate: FrameRate) -> i64 {
        rate.period_ns() / 2 - 4 * clock_tolerance_ns(rate.period_ns())
    }

    /// Number of groups since the start whose frames are known to belong to one
    /// pulse each. A group is confirmed once its index is below this value. That
    /// is never withdrawn, whatever the following groups show.
    pub const fn confirmed_groups(&self) -> u64 {
        self.confirmed
    }

    pub const fn fault(&self) -> Option<&PairingFault> {
        self.fault.as_ref()
    }

    /// Judges the next group. `deliveries` holds one entry per camera, `None`
    /// where no frame was received.
    ///
    /// After a fault the same fault is returned for every further group.
    ///
    /// # Panics
    ///
    /// If `deliveries` does not have one entry per camera.
    pub fn observe(
        &mut self,
        deliveries: &[Option<Delivery>],
    ) -> Result<GroupStatus, PairingFault> {
        assert_eq!(
            deliveries.len(),
            self.offsets.camera_count(),
            "a group has one entry per camera"
        );
        if let Some(fault) = &self.fault {
            return Err(fault.clone());
        }
        let result = self.judge(deliveries);
        if let Err(fault) = &result {
            self.fault = Some(fault.clone());
        }
        result
    }

    fn judge(&mut self, deliveries: &[Option<Delivery>]) -> Result<GroupStatus, PairingFault> {
        let period = i128::from(self.period_ns);
        let index = self.received;
        self.received += 1;
        let mut previous = self.previous.take();

        let frames: Vec<Frame> = deliveries
            .iter()
            .enumerate()
            .map(|(camera, delivery)| {
                let before = previous.as_ref().and_then(|p| p.frames[camera].delivery);
                Frame::new(*delivery, before, camera, &self.offsets)
            })
            .collect();
        let earliest = frames.iter().filter_map(|f| f.aligned_ns.ok()).min();
        let predicted = previous.as_ref().map(|p| p.expected_ns + period);

        // Two groups establish the expected time. After that no transfer can be
        // half a period early, so such a frame belongs to another pulse and must
        // not move the expected time.
        let implausible =
            |ns: i128| index >= 2 && predicted.is_some_and(|p| 2 * (ns - p) <= -period);
        let expected_ns = match (predicted, earliest) {
            (Some(predicted), Some(earliest)) if !implausible(earliest) => {
                earliest.min(predicted + i128::from(clock_tolerance_ns(self.period_ns)))
            }
            (Some(predicted), _) => predicted,
            (None, earliest) => earliest.unwrap_or_default(),
        };
        // Now that a second group is known, the first one can be measured again.
        if index == 1
            && let Some(first) = &mut previous
        {
            first.expected_ns = first.expected_ns.min(expected_ns - period);
        }
        let group = Group {
            frames,
            expected_ns,
            period_ns: period,
        };

        let shifted: Vec<usize> = (0..group.frames.len())
            .filter(|&camera| match group.position(camera) {
                Some(Position::Early) => true,
                Some(Position::Late) => previous
                    .as_ref()
                    .is_some_and(|p| p.position(camera) == Some(Position::Late)),
                Some(Position::OnTime) | None => false,
            })
            .collect();
        let late: Vec<LateFrame> = (0..group.frames.len())
            .filter(|&camera| group.position(camera) == Some(Position::Late))
            .filter_map(|camera| {
                let lag_ns = saturate(group.lag_ns(camera)?);
                Some(LateFrame { camera, lag_ns })
            })
            .collect();

        if let Some(cause) = group.fault_cause(shifted, !late.is_empty()) {
            let mut groups = Vec::with_capacity(2);
            if self.confirmed < index
                && let Some(previous) = &previous
            {
                groups.push(previous.evidence(index - 1, index >= 2 || earliest.is_some()));
            }
            groups.push(group.evidence(index, index > 0));
            return Err(PairingFault {
                cause,
                period_ns: self.period_ns,
                groups,
            });
        }

        // Without a fault every camera was on time in this group or in the one
        // before it.
        self.confirmed = match index {
            0 => 0,
            _ if late.is_empty() => index + 1,
            _ => index,
        };
        self.previous = Some(group);
        Ok(GroupStatus {
            group: index,
            confirmed_groups: self.confirmed,
            late,
        })
    }
}

/// Includes the error of a period rounded to whole nanoseconds.
const fn clock_tolerance_ns(period_ns: i64) -> i64 {
    period_ns / CLOCK_TOLERANCE + 1
}

fn saturate(ns: i128) -> i64 {
    i64::try_from(ns).unwrap_or(if ns < 0 { i64::MIN } else { i64::MAX })
}

/// Why a frame says nothing about its pulse.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Defect {
    NoTimestamp,
    ClockWentBack,
    DeliveryNumber,
    Missing,
}

struct Frame {
    delivery: Option<Delivery>,
    before: Option<Delivery>,
    interval_ns: Option<i64>,
    /// Transfer time without the expected offset of the camera.
    aligned_ns: Result<i128, Defect>,
}

impl Frame {
    fn new(
        delivery: Option<Delivery>,
        before: Option<Delivery>,
        camera: usize,
        offsets: &TransferOffsets,
    ) -> Self {
        let time = |delivery: Option<Delivery>| delivery?.timestamp_ns.filter(|&ns| ns > 0);
        let interval_ns = time(delivery)
            .zip(time(before))
            .map(|(now, then)| saturate(i128::from(now) - i128::from(then)));
        let consecutive = |delivery: Delivery| {
            before.is_none_or(|b| b.number.checked_add(1) == Some(delivery.number))
        };
        let aligned_ns = match (delivery, time(delivery)) {
            (None, _) => Err(Defect::Missing),
            (Some(delivery), _) if !consecutive(delivery) => Err(Defect::DeliveryNumber),
            (Some(_), None) => Err(Defect::NoTimestamp),
            (Some(_), Some(_)) if interval_ns.is_some_and(|ns| ns <= 0) => {
                Err(Defect::ClockWentBack)
            }
            (Some(_), Some(ns)) => Ok(offsets.aligned_ns(camera, ns)),
        };
        Self {
            delivery,
            before,
            interval_ns,
            aligned_ns,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Position {
    Early,
    OnTime,
    Late,
}

struct Group {
    frames: Vec<Frame>,
    expected_ns: i128,
    period_ns: i128,
}

impl Group {
    fn lag_ns(&self, camera: usize) -> Option<i128> {
        let aligned_ns = self.frames[camera].aligned_ns.ok()?;
        Some(aligned_ns - self.expected_ns)
    }

    fn position(&self, camera: usize) -> Option<Position> {
        let lag_ns = self.lag_ns(camera)?;
        Some(if 2 * lag_ns >= self.period_ns {
            Position::Late
        } else if 2 * lag_ns <= -self.period_ns {
            Position::Early
        } else {
            Position::OnTime
        })
    }

    fn fault_cause(&self, shifted: Vec<usize>, any_late: bool) -> Option<PairingFaultCause> {
        // Wrong pairing says more about the images than a failed delivery, so
        // it is reported even if both happen in one group.
        if !shifted.is_empty() {
            let pulses = |camera: usize| {
                let lag_ns = self.lag_ns(camera)?;
                Some((lag_ns as f64 / self.period_ns as f64).round())
            };
            let together = shifted.len() == self.frames.len()
                && shifted.iter().all(|&c| pulses(c) == pulses(shifted[0]));
            return Some(if together {
                PairingFaultCause::UnexplainedInterval
            } else {
                PairingFaultCause::DifferentFrameTriggers { cameras: shifted }
            });
        }
        let with = |defect| {
            let cameras: Vec<usize> = (0..self.frames.len())
                .filter(|&camera| self.frames[camera].aligned_ns == Err(defect))
                .collect();
            (!cameras.is_empty()).then_some(cameras)
        };
        if let Some(cameras) = with(Defect::NoTimestamp) {
            Some(PairingFaultCause::MissingTimestamp { cameras })
        } else if let Some(cameras) = with(Defect::ClockWentBack) {
            Some(PairingFaultCause::ClockWentBack { cameras })
        } else if let Some(cameras) = with(Defect::DeliveryNumber) {
            Some(PairingFaultCause::DeliveryNumber { cameras })
        } else {
            with(Defect::Missing).map(|cameras| {
                if any_late {
                    PairingFaultCause::UnexplainedInterval
                } else {
                    PairingFaultCause::MissingCamera { cameras }
                }
            })
        }
    }

    /// `established` says whether two groups fixed the expected time.
    fn evidence(&self, index: u64, established: bool) -> GroupEvidence {
        let frames = self.frames.iter().enumerate();
        GroupEvidence {
            group: index,
            frames: frames
                .map(|(camera, frame)| FrameEvidence {
                    delivery: frame.delivery,
                    previous_number: frame.before.map(|delivery| delivery.number),
                    interval_ns: frame.interval_ns,
                    lag_ns: self.lag_ns(camera).map(saturate),
                    on_time: established && self.position(camera) == Some(Position::OnTime),
                })
                .collect(),
        }
    }
}
