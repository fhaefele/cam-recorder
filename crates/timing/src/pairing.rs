use std::{
    collections::VecDeque,
    ops::{Range, RangeInclusive},
};

use cam_recorder_events::DeviceNanos;

use crate::{CameraTiming, FrameRate, applied::TransferOffsets, contradiction::camera_name};

/// A delay that ends comes closer to its pulse by at least one part in this many
/// of a period with every frame.
const DELAY_RECOVERY: i128 = 20;

/// Delays come from the host and the link, so they last for some time and not
/// for some number of groups.
const LONGEST_DELAY_MS: f64 = 80.0;

/// One frame as the driver delivered it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Delivery {
    /// Counts the deliveries of this camera. It does not reveal skipped pulses.
    pub number: u64,
    /// End of the transfer. Drivers report an unavailable time as 0, which is treated
    /// like `None`.
    pub timestamp_ns: Option<DeviceNanos>,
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
    /// Position of the group since the start of the pulses, from 0.
    pub group: u64,
    /// See [`PulseRun::confirmed`](crate::PulseRun::confirmed).
    pub confirmed: Range<u64>,
    /// Frames that later groups have to explain as a delay.
    pub late: Vec<LateFrame>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PairingFaultCause {
    /// These cameras delivered frames of another pulse than their group.
    DifferentFrameTriggers {
        cameras: Vec<usize>,
    },
    /// All cameras are late and may have moved by the same number of pulses, which can also be
    /// if the last frame of some has no usable timestamp. Or a camera was late and an
    /// incomplete group ends the run before the reason is known.
    UnexplainedInterval,
    /// A frame arrived before its pulse could have caused it, so the expected
    /// time was wrong. That can have any camera as its origin, and nothing that
    /// is not confirmed can be trusted.
    WrongTimeBase,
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
    /// The frame is known to show the pulse of its group. `false` also covers frames
    /// about which nothing is known, which are all while settling. It needs the comparison
    /// with the pulse counter for this frame or a later one of the camera.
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
    /// The first doubtful group and all later ones up to the group that revealed
    /// the fault, oldest first. The first entry is the one to report: it is where
    /// a skip happened, even if later groups were needed to recognise it.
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
            | PairingFaultCause::WrongTimeBase
            | PairingFaultCause::MissingTimestamp { .. }
            | PairingFaultCause::ClockWentBack { .. } => "frame-trigger-correspondence",
            PairingFaultCause::DeliveryNumber { .. } => "delivery-id-discontinuity",
            PairingFaultCause::MissingCamera { .. } => "acquisition-error",
        }
    }

    /// Reason for the operator. `names` holds one name per camera.
    pub fn reason<S: AsRef<str>>(&self, names: &[S]) -> String {
        let list = |cameras: &[usize]| {
            let cameras: Vec<_> = cameras.iter().map(|&c| camera_name(names, c)).collect();
            cameras.join(", ")
        };
        let unverifiable = |problem: &str, cameras: &[usize]| {
            format!(
                "imaWorx cannot verify Frame Trigger correspondence: {problem} for {}",
                list(cameras)
            )
        };
        let too_late = |problem: &str, cameras: &[usize]| {
            format!(
                "imaWorx deliveries {problem}: frames of {} came too late for their group",
                list(cameras)
            )
        };
        match &self.cause {
            PairingFaultCause::MissingTimestamp { cameras } => {
                unverifiable("missing FG timestamp", cameras)
            }
            PairingFaultCause::ClockWentBack { cameras } => {
                unverifiable("FG timestamp did not advance", cameras)
            }
            PairingFaultCause::MissingCamera { cameras } => format!(
                "no frame before the capture deadline from {}",
                list(cameras)
            ),
            PairingFaultCause::WrongTimeBase => unverifiable(
                "a frame arrived before its Frame Trigger",
                self.earliest_camera().as_slice(),
            ),
            PairingFaultCause::DifferentFrameTriggers { cameras } => {
                too_late("span different Frame Triggers", cameras)
            }
            PairingFaultCause::UnexplainedInterval => too_late(
                "contain an unexplained Frame Trigger interval",
                &self.late_cameras(),
            ),
            PairingFaultCause::DeliveryNumber { cameras } => format!(
                "delivery identifier is not consecutive for {}",
                list(cameras)
            ),
        }
    }

    fn late_cameras(&self) -> Vec<usize> {
        let is_late = |camera: &usize| {
            let mut lags = self
                .groups
                .iter()
                .filter_map(|group| group.frames.get(*camera)?.lag_ns);
            let period_ns = i128::from(self.period_ns);
            lags.any(|ns| 2 * i128::from(ns) >= period_ns)
        };
        let cameras = 0..self.groups.first().map_or(0, |group| group.frames.len());
        cameras.filter(is_late).collect()
    }

    /// The one whose last frame came first, compared with the expected time.
    fn earliest_camera(&self) -> Option<usize> {
        let frames = self.groups.last()?.frames.iter().enumerate();
        let lags = frames.filter_map(|(camera, frame)| Some((frame.lag_ns?, camera)));
        lags.min().map(|(_, camera)| camera)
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
/// hurried, and it moves forward by at most `s` per group to follow a generator
/// that runs slightly slow. `s` is the most by which a period differs from the
/// applied one if the rate differs by up to 200 ppm. The *lag* of a frame is its
/// distance from this time after the expected offset of its camera has been
/// subtracted. A frame that lags by at least half a period is *late*.
///
/// A camera that skips a pulse is behind by a whole period in that group and in
/// every later one. A delay ends, and until then every frame comes closer to its
/// pulse. So a camera may be late as long as
///
/// - each late frame is at least one twentieth of a period closer to its pulse than all
///   before it,
/// - it is late in no more than [`longest_delay`](Self::longest_delay) groups in a row, and
/// - no late frame lags by more periods than there are groups left for the delay,
///   including the one that ends it. The frames of a camera arrive in order, so a later
///   frame would come after the one that has to be on time.
///
/// Otherwise it is a fault, reported from the first late group. All cameras are measured
/// against the same time and not against each other, so skips of several cameras cannot
/// hide one another.
///
/// One frame on time proves that its camera skipped nothing before it. Hence a
/// group is confirmed as soon as every camera was on time in it or in a later
/// group. Normally that is the group itself. After a late frame it takes until
/// the camera is on time again, at most `longest_delay` groups.
///
/// # Settling
///
/// The expected time is not known at the start, because the first frames may be
/// delayed themselves. The first [`settling_groups`](Self::settling_groups) are
/// never confirmed and must not become part of a recording. One more than the
/// longest delay is needed: then a camera that skipped nothing has delivered at
/// least one frame without delay, whatever happened at the start. A skip that shows
/// during the settling groups is a fault like any other.
///
/// If only one pulse is skipped, it is found even if the delays at the start do not
/// shrink, as long as they end within `longest_delay` groups and stay below one
/// period.
///
/// # Bound
///
/// All guarantees need the following. Let every frame deviate from its pulse by
/// between `-a` and `+b`, except for delays as described above that bring it back
/// within `b` after at most `d` groups, the longest delay. At least one frame
/// without delay ends each of them. Let the generator differ from the applied rate
/// by at most 200 ppm. Exposure and readout are rounded to
/// 1 ns, which counts as a deviation.
///
/// The frames of a camera arrive in order. So a delayed frame lags by less than `d`
/// periods and `b`, for which the [capture deadline](crate::capture_deadline)
/// allows, and the last frame of a delay by less than one period and `b`.
///
/// This has to hold for *all pulses of a camera, including those it skips*: for each
/// skipped pulse there must be a time at which its frame could have come. A skipped
/// pulse may lie inside a delay, or separate two delays if the first one had ended
/// by then. [What timestamps cannot show](#what-timestamps-cannot-show) has an
/// example that breaks this rule.
///
/// The expected time is never earlier than the true time by more than `a`. It is
/// later by at most `b` when a frame within `b` has corrected it. Until the next
/// correction it gains `s` per group by moving forward, and `s` per pulse by a
/// generator that runs fast.
///
/// - While a camera has not skipped a pulse, it corrects the time after at most
///   `d` groups.
/// - The longest time without a correction follows if every camera skips one
///   just then. The last of them can be delayed for `d` groups, skip the pulse
///   that would have ended the delay and be delayed for `d` groups again. Its
///   next frame comes `2 * d + 1` groups after the last correction and shows a
///   pulse that is `2 * d + 2` later. If the time were still wrong enough then,
///   this frame would look on time.
///
/// Therefore
///
/// - a frame within the bounds lags by at most `a + b`, and
/// - the first frame without delay after a skipped pulse lags by at least one
///   period minus `a + b + (4 * d + 3) * s`.
///
/// Both fall on the correct side of half a period when `a + b` is below half a
/// period minus `(4 * d + 3) * s`, which is
/// [`jitter_bound_ns`](Self::jitter_bound_ns). Up to that spread jitter is never
/// reported, and a skipped pulse is always reported and its group never
/// confirmed, except for what timestamps cannot show. At 200 Hz the bound is
/// 2.432 ms. Undisturbed cameras stayed within 0.51 ms. Under load a camera was
/// delayed by 5.97 ms and stayed above 0.5 ms for nine more groups.
///
/// A frame that is early by half a period, compared with the time of any of the
/// last groups, shows that this time was wrong. A fast generator moves the
/// pulses by `s` per group, which is allowed for. So this cannot happen within
/// the bound either.
///
/// A skip is reported one group later if all deviations lie within 0.045 periods, and at
/// the latest when the longest delay is over.
///
/// # What timestamps cannot show
///
/// - **Cameras that all skip equally many pulses while settling,** the same ones or
///   different ones. For a single camera that is every skip. The groups after that
///   are paired correctly.
/// - **Two delays with a skipped pulse between them whose frame would have had no
///   time to arrive,** if they happen while settling and another camera skips more
///   pulses. At 50 Hz, let camera A deliver pulses 0 and 1 with delays of 34 and
///   32 ms, skip pulse 2 and deliver the next four with 18, 16, 14 and 12 ms, and
///   let camera B skip pulses 0 and 1. The frame of pulse 1 comes after the time at
///   which one of pulse 2 would have been due, and both delays together are too long
///   for one. Up to group 5 the timestamps are those of two undisturbed cameras, so
///   that group is confirmed although it shows pulses 6 and 7.
/// - **A camera that is delayed for longer than `longest_delay` from the start on.**
///   It can hide a skip of another camera.
///
/// So timestamps alone prove nothing. In all these cases a camera has fewer frames than
/// there were pulses, and the comparison with the pulse counter in
/// [`PulseRun`](crate::PulseRun) shows that.
pub(crate) struct PairingMonitor {
    offsets: TransferOffsets,
    rate: FrameRate,
    /// Most by which the pulses move against the applied period per group.
    drift_ns: i64,
    longest_delay: u64,
    settling_groups: u64,
    received: u64,
    confirmed_end: u64,
    /// Last delivery of each camera.
    last: Vec<Option<Delivery>>,
    /// Phase of the expected time in the last group.
    expected_ns: Option<i128>,
    /// The same for the last groups since the time is established.
    settled_ns: VecDeque<i128>,
    /// Groups that wait for a camera to be on time, oldest first. While settling these
    /// are all groups.
    open: VecDeque<Group>,
    fault: Option<PairingFault>,
}

impl PairingMonitor {
    /// Largest number of groups in a row in which a camera may be late, and so
    /// the largest number that can wait for confirmation.
    ///
    /// These are the periods in 80 ms, rounded up, but at least 4 and at most 16.
    /// Above 200 Hz the tolerated time is therefore shorter than 80 ms.
    pub const fn longest_delay(rate: FrameRate) -> u64 {
        let periods = (rate.hz() * LONGEST_DELAY_MS / 1000.0).ceil();
        periods.clamp(4.0, 16.0) as u64
    }

    /// Number of groups after a start that only establish the expected time.
    /// Recording can begin with the group after them.
    pub const fn settling_groups(rate: FrameRate) -> u64 {
        Self::longest_delay(rate) + 1
    }

    /// # Panics
    ///
    /// If `cameras` is empty.
    pub fn new(rate: FrameRate, cameras: &[CameraTiming]) -> Self {
        assert!(
            !cameras.is_empty(),
            "a camera group has at least one camera"
        );
        let settling_groups = Self::settling_groups(rate);
        Self {
            offsets: TransferOffsets::new(cameras),
            rate,
            drift_ns: rate.drift_ns(),
            longest_delay: Self::longest_delay(rate),
            settling_groups,
            received: 0,
            confirmed_end: settling_groups,
            last: vec![None; cameras.len()],
            expected_ns: None,
            settled_ns: VecDeque::new(),
            open: VecDeque::new(),
            fault: None,
        }
    }

    /// Spread of the transfer times, from the earliest to the latest deviation,
    /// below which every skip is found and no jitter is reported.
    pub const fn jitter_bound_ns(rate: FrameRate) -> i64 {
        let steps = 4 * Self::longest_delay(rate) as i64 + 3;
        rate.period_ns() / 2 - steps * rate.drift_ns()
    }

    /// The groups whose frames belong to one pulse each as far as the timestamps can tell.
    /// The range starts after the settling groups and is empty until one is confirmed. No
    /// group ever leaves it.
    ///
    /// Whether a recording may be published also depends on the pulse counter, see
    /// [`PulseRun::judge`](crate::PulseRun::judge).
    pub const fn confirmed(&self) -> Range<u64> {
        self.settling_groups..self.confirmed_end
    }

    pub const fn fault(&self) -> Option<&PairingFault> {
        self.fault.as_ref()
    }

    /// Takes the word of the timestamps back that a frame shows the pulse of its group, unless
    /// the comparison has shown it too. `shown` holds the number of first frames of each camera
    /// for which it has.
    pub(crate) fn trust_only(&mut self, shown: impl Iterator<Item = u64> + Clone) {
        let groups = self.fault.iter_mut().flat_map(|fault| &mut fault.groups);
        for group in groups {
            for (frame, shown) in group.frames.iter_mut().zip(shown.clone()) {
                frame.on_time &= shown > group.group;
            }
        }
    }

    /// Judges the next group. `deliveries` holds one entry per camera, `None`
    /// where no frame was received before the capture deadline.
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
        let period = i128::from(self.rate.period_ns());
        let index = self.received;
        self.received += 1;

        let pulse_ns = i128::from(index) * period;
        let frames: Vec<Frame> = deliveries
            .iter()
            .zip(&self.last)
            .enumerate()
            .map(|(camera, (&delivery, &before))| {
                Frame::new(delivery, before, |ns| {
                    self.offsets.aligned_ns(camera, ns) - pulse_ns
                })
            })
            .collect();
        self.last.copy_from_slice(deliveries);
        let earliest = frames.iter().filter_map(|f| f.phase_ns.ok()).min();

        let drift = i128::from(self.drift_ns);
        // Once the time is established it cannot be half a period too late. A
        // generator that runs fast may have moved the pulses since then.
        let too_early = (1..)
            .zip(self.settled_ns.iter().rev())
            .map(|(age, &settled_ns)| settled_ns - age * drift)
            .max()
            .zip(earliest)
            .is_some_and(|(latest, earliest)| 2 * (latest - earliest) >= period);
        let expected_ns = match (self.expected_ns, earliest) {
            (Some(before), Some(earliest)) if !too_early => Some(earliest.min(before + drift)),
            (Some(before), _) => Some(before),
            (None, earliest) => earliest,
        };
        if index < self.settling_groups {
            // The groups received so far can now be measured more precisely.
            for group in &mut self.open {
                group.expected_ns = group.expected_ns.min(expected_ns);
            }
        }
        self.open.push_back(Group {
            index,
            frames,
            expected_ns,
            period_ns: period,
        });

        let runs: Vec<Option<LateRun>> = (0..self.offsets.camera_count())
            .map(|camera| self.late_run(camera))
            .collect();
        let first_open = runs.iter().flatten().map(|run| run.first_group).min();
        if let Some(cause) = self.fault_cause(too_early, &runs) {
            let first = first_open.unwrap_or(index);
            if !too_early {
                self.confirmed_end = self.confirmed_end.max(first);
            }
            let groups = self.open.iter().filter(|group| group.index >= first);
            let trusted = |group: &Group| !too_early && group.index >= self.settling_groups;
            return Err(PairingFault {
                period_ns: self.rate.period_ns(),
                groups: groups.map(|group| group.evidence(trusted(group))).collect(),
                cause,
            });
        }

        let resolved = first_open.unwrap_or(index + 1);
        if index + 1 >= self.settling_groups {
            self.confirmed_end = self.confirmed_end.max(resolved);
            self.settled_ns.extend(expected_ns);
            if self.settled_ns.len() as u64 > self.settling_groups {
                self.settled_ns.pop_front();
            }
        }
        self.expected_ns = expected_ns;
        let late = self.open.back().map(Group::late_frames).unwrap_or_default();
        if index + 1 >= self.settling_groups {
            self.open.retain(|group| group.index >= resolved);
        }
        Ok(GroupStatus {
            group: index,
            confirmed: self.confirmed(),
            late,
        })
    }

    /// The uninterrupted late frames of a camera up to now, if there are any. A last
    /// group that says nothing about the camera is left out.
    fn late_run(&self, camera: usize) -> Option<LateRun> {
        let period = i128::from(self.rate.period_ns());
        let drift = i128::from(self.drift_ns);
        let groups = self.open.iter().rev();
        let mut run: Vec<(u64, i128, i128)> = groups
            .skip_while(|group| group.frames[camera].phase_ns.is_err())
            .take_while(|group| group.position(camera) == Some(Position::Late))
            .filter_map(|group| {
                let phase_ns = group.frames[camera].phase_ns.ok()?;
                Some((group.index, phase_ns, group.lag_ns(camera)?))
            })
            .collect();
        run.reverse();
        let &(first_group, mut closest_ns, _) = run.first()?;
        let &(.., latest_lag_ns) = run.last()?;
        // A slow generator hides a part of the recovery.
        let recovers = run.iter().skip(1).all(|&(_, phase_ns, _)| {
            let recovered_ns = closest_ns - phase_ns + drift;
            closest_ns = closest_ns.min(phase_ns);
            DELAY_RECOVERY * recovered_ns >= period
        });
        let ends_in_time = run.iter().zip(0..).all(|(&(.., lag_ns), late_before)| {
            // The groups that the delay may still last, and the one that ends it.
            let left = self.longest_delay.saturating_sub(late_before);
            *self.rate.periods_in(lag_ns).start() <= left
        });
        Some(LateRun {
            first_group,
            is_skip: !recovers || !ends_in_time || run.len() as u64 > self.longest_delay,
            periods_behind: self.rate.periods_in(latest_lag_ns),
        })
    }

    fn fault_cause(&self, too_early: bool, runs: &[Option<LateRun>]) -> Option<PairingFaultCause> {
        if too_early {
            return Some(PairingFaultCause::WrongTimeBase);
        }
        let group = self.open.back()?;
        // Wrong pairing says more about the images than a failed delivery, so
        // it is reported even if both happen in one group.
        let is_skip = |run: &&LateRun| run.is_skip;
        let cameras: Vec<usize> = (0..runs.len())
            .filter(|&camera| runs[camera].as_ref().is_some_and(|run| run.is_skip))
            .collect();
        if !cameras.is_empty() {
            // All cameras may have skipped the same pulses if one number fits them all. A
            // camera that is only delayed may be further behind, and one whose last frame says
            // nothing may have skipped any number.
            let has_kept_up = |camera| {
                let position = group.position(camera);
                matches!(position, Some(Position::OnTime | Position::Early))
            };
            let is_known = |camera| group.position(camera).is_some();
            let least = runs.iter().flatten().filter(is_skip);
            let least = least.map(|run| *run.periods_behind.start());
            let known = (0..runs.len()).filter(|&camera| is_known(camera));
            let most =
                known.filter_map(|camera| Some(*runs[camera].as_ref()?.periods_behind.end()));
            let together = !(0..runs.len()).any(has_kept_up) && least.max() <= most.min();
            return Some(if together {
                PairingFaultCause::UnexplainedInterval
            } else {
                PairingFaultCause::DifferentFrameTriggers { cameras }
            });
        }
        let with = |defect| {
            let cameras: Vec<usize> = (0..group.frames.len())
                .filter(|&camera| group.frames[camera].phase_ns == Err(defect))
                .collect();
            (!cameras.is_empty()).then_some(cameras)
        };
        Some(if let Some(cameras) = with(Defect::NoTimestamp) {
            PairingFaultCause::MissingTimestamp { cameras }
        } else if let Some(cameras) = with(Defect::ClockWentBack) {
            PairingFaultCause::ClockWentBack { cameras }
        } else if let Some(cameras) = with(Defect::DeliveryNumber) {
            PairingFaultCause::DeliveryNumber { cameras }
        } else {
            let cameras = with(Defect::Missing)?;
            if runs.iter().any(Option::is_some) {
                PairingFaultCause::UnexplainedInterval
            } else {
                PairingFaultCause::MissingCamera { cameras }
            }
        })
    }
}

pub(crate) fn saturate(ns: i128) -> i64 {
    i64::try_from(ns).unwrap_or(if ns < 0 { i64::MIN } else { i64::MAX })
}

/// The late frames of a camera in a row, up to its last one.
struct LateRun {
    first_group: u64,
    /// The lag does not end the way a delay does.
    is_skip: bool,
    /// Lag of the last frame in whole periods. A delay may be a part of it.
    periods_behind: RangeInclusive<u64>,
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
    /// Transfer time without the expected offset of the camera and without the
    /// periods since the first group. It stays constant while nothing is skipped.
    phase_ns: Result<i128, Defect>,
}

impl Frame {
    fn new(
        delivery: Option<Delivery>,
        before: Option<Delivery>,
        phase_ns: impl Fn(u64) -> i128,
    ) -> Self {
        let time = |delivery: Option<Delivery>| {
            let DeviceNanos(ns) = delivery?.timestamp_ns?;
            (ns > 0).then_some(ns)
        };
        let interval_ns = time(delivery)
            .zip(time(before))
            .map(|(now, then)| saturate(i128::from(now) - i128::from(then)));
        let consecutive = |delivery: Delivery| {
            before.is_none_or(|b| b.number.checked_add(1) == Some(delivery.number))
        };
        let phase_ns = match (delivery, time(delivery)) {
            (None, _) => Err(Defect::Missing),
            (Some(delivery), _) if !consecutive(delivery) => Err(Defect::DeliveryNumber),
            (Some(_), None) => Err(Defect::NoTimestamp),
            (Some(_), Some(_)) if interval_ns.is_some_and(|ns| ns <= 0) => {
                Err(Defect::ClockWentBack)
            }
            (Some(_), Some(ns)) => Ok(phase_ns(ns)),
        };
        Self {
            delivery,
            before,
            interval_ns,
            phase_ns,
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
    index: u64,
    frames: Vec<Frame>,
    /// Phase at which the frames were expected.
    expected_ns: Option<i128>,
    period_ns: i128,
}

impl Group {
    fn lag_ns(&self, camera: usize) -> Option<i128> {
        Some(self.frames[camera].phase_ns.ok()? - self.expected_ns?)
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

    fn late_frames(&self) -> Vec<LateFrame> {
        (0..self.frames.len())
            .filter(|&camera| self.position(camera) == Some(Position::Late))
            .filter_map(|camera| {
                let lag_ns = saturate(self.lag_ns(camera)?);
                Some(LateFrame { camera, lag_ns })
            })
            .collect()
    }

    fn evidence(&self, trusted: bool) -> GroupEvidence {
        let frames = self.frames.iter().enumerate();
        GroupEvidence {
            group: self.index,
            frames: frames
                .map(|(camera, frame)| FrameEvidence {
                    delivery: frame.delivery,
                    previous_number: frame.before.map(|delivery| delivery.number),
                    interval_ns: frame.interval_ns,
                    lag_ns: self.lag_ns(camera).map(saturate),
                    on_time: trusted && self.position(camera) == Some(Position::OnTime),
                })
                .collect(),
        }
    }
}
