use std::{collections::VecDeque, ops::Range};

use crate::{CameraTiming, FrameRate, TransferOffsets};

/// A delay that ends comes closer to its pulse by at least one part in this many
/// of a period with every frame.
const DELAY_RECOVERY: i128 = 20;

/// What a camera shows at least when it skips a pulse, in hundredths of a period:
/// how much longer than usual it paused, and that pause and its lag together.
///
/// Both are about one period after a skip. If the pulse was skipped long before
/// and only the expected time has changed, there is a lag but no pause, unless the
/// camera is delayed as well. The limits lie closer to a real skip than to that
/// case, because taking a hidden skip for a new one can make a wrong recording
/// valid, and the opposite mistake only costs a good one.
const LEAST_PAUSE: i128 = 70;
const LEAST_PAUSE_AND_LAG: i128 = 170;

/// Delays come from the host and the link, so they last for some time and not
/// for some number of groups.
const LONGEST_DELAY_MS: f64 = 80.0;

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
    /// Position of the group since the start of the pulses, from 0.
    pub group: u64,
    /// See [`PairingMonitor::confirmed`].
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
    /// All cameras are late and may have moved by the same number of pulses, or a
    /// camera was late and an incomplete group ends the run before the reason is
    /// known.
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
    /// The frame is known to belong to the same pulse as all others of its group
    /// that are on time. `false` also covers frames about which nothing is known,
    /// such as all frames of the settling groups.
    pub on_time: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupEvidence {
    pub group: u64,
    /// One entry per camera.
    pub frames: Vec<FrameEvidence>,
}

/// How many pulses up to a fault a camera may have left without a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MissingFrames {
    pub camera: usize,
    pub at_least: u64,
    /// `None` if nothing sets a limit: the last group has no frame of the camera, or the
    /// expected time is not established, was wrong or may have been wrong.
    ///
    /// The number can be too low if the timestamp of the last frame is unusable, if all
    /// cameras were late from the start on, or if one frame is very late and the next one
    /// early. The verdict is then stricter than necessary.
    pub at_most: Option<u64>,
}

/// The end of trustworthy pairing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairingFault {
    pub cause: PairingFaultCause,
    pub period_ns: i64,
    /// The first doubtful group and all later ones up to the group that revealed
    /// the fault, oldest first. The first entry is the one to report: it is where
    /// a skip happened, even if later groups were needed to recognise it. All
    /// groups before it are confirmed, except for those that were
    /// [settling](PairingMonitor::settling_groups) and unless
    /// [`keeps_confirmed`](Self::keeps_confirmed) is false.
    pub groups: Vec<GroupEvidence>,
    /// What the frames say about the number of missing ones, for every camera
    /// that can miss any. All other cameras have delivered a frame for every
    /// pulse. See [`PairingMonitor`] for the reasoning.
    pub missing: Vec<MissingFrames>,
    /// Whether the groups confirmed before the fault keep their proof. If not,
    /// the expected time was wrong or may have been wrong when they were
    /// confirmed. Then only counts that agree about the whole run can prove them,
    /// and only if [`missing`](Self::missing) does not say that a frame is missing.
    /// What may be missing is no excuse for counts that differ.
    pub keeps_confirmed: bool,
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
            PairingFaultCause::WrongTimeBase => {
                "imaWorx cannot verify Frame Trigger correspondence: \
                 a frame arrived before its Frame Trigger"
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
/// hurried, and it moves forward by at most `s` per group to follow a generator
/// that runs slightly slow. `s` is the most by which a period differs from the
/// applied one if the rate differs by up to 200 ppm. The *lag* of a frame is its
/// distance from this time after the expected offset of its camera has been
/// subtracted. A frame that lags by at least half a period is *late*.
///
/// A camera that skips a pulse is behind by a whole period in that group and in
/// every later one. A delay ends, and until then every frame comes closer to its
/// pulse. So a camera may be late as long as each late frame is at least one
/// twentieth of a period closer to its pulse than all before it, but in no more
/// groups in a row than [`longest_delay`](Self::longest_delay). Otherwise it is a fault,
/// reported from the first late group. All cameras are measured against the same
/// time and not against each other, so skips of several cameras cannot hide one
/// another.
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
/// confirmed, except for what timestamps cannot show. At 200 Hz the bound is 2.432 ms. Undisturbed cameras stayed within
/// 0.51 ms. Under load a camera was delayed by 5.97 ms and stayed above 0.5 ms
/// for nine more groups.
///
/// A frame that is early by half a period, compared with the time of any of the
/// last groups, shows that this time was wrong. A fast generator moves the
/// pulses by `s` per group, which is allowed for. So this cannot happen within
/// the bound either.
///
/// # Missing frames
///
/// A fault does not only end the pairing. It also has to say whether a camera
/// skipped its pulse among the doubtful groups or long before, hidden by an
/// expected time that was too late. For that the frame before the late ones is
/// measured again with the expected time of now, and the camera's own *pause* is
/// used: by how much two frames of it are further apart than their groups. After
/// a skip among the doubtful groups
///
/// - the frame before the late ones is still on time, and
/// - at one place among them the camera paused for at least 0.7 periods, and
///   together with the lag this makes at least 1.7 periods, in that frame and in
///   all later ones.
///
/// Otherwise the confirmed groups lose their proof. That also happens if a camera
/// skips a pulse while the rest of a large delay drains, if the frame just before
/// the skip is late by more than about 0.3 periods, or if the one just after it is
/// early by more than about 0.15 periods. It costs good groups but proves no
/// wrong one.
///
/// How many frames each camera misses is a range, and one rule gives it for every
/// fault:
///
/// - *At least* what the frames prove. One is missing if the lag of the camera does not
///   end like a delay. A late frame lags by less than `d` periods and a half without a
///   skip, so all further periods in the lag of any doubtful frame are missing frames. To
///   these come the frames that the driver counted and lost before the last one.
/// - *At most* as many as there are periods in the lag of its last frame, and in its
///   pause since the frame before the late ones, each rounded. A frame never comes
///   before its pulse, and that frame was on time. A part of both may be a delay.
///
/// Periods are counted with the exact rate and with the 200 ppm by which the generator may
/// differ from it, because a long pause adds both up.
///
/// A source that fails concerns only its own camera, and the least number always stays,
/// also what earlier frames of the camera have proven:
///
/// - If the last frame has no timestamp, or one that did not advance, nothing shows that
///   more frames are missing than the least number. So no more are excused. The camera may
///   have skipped a pulse just then, but also long before, hidden by a delay.
/// - If the last group has no frame of the camera, there is no upper limit.
/// - While settling, or if the confirmed groups lose their proof, no camera has an upper
///   limit, because the expected time may still be too late.
///
/// As long as all deviations lie within 0.14 periods, a skip costs none of the
/// groups before it. Within 0.045 periods it is reported one group later.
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
///   that group is confirmed although it shows pulses 6 and 7. It loses its proof
///   as soon as camera A delivers a frame without delay.
/// - **A camera that is delayed for longer than `longest_delay` from the start on.**
///   It can hide a skip of another camera.
///
/// In all these cases a camera has fewer frames than there were pulses. The [comparison
/// while pulses run](crate::PulseRun#comparison-while-pulses-run) does not cover it from
/// then on, so nothing is proven that these cases could make wrong. The [comparison at the
/// stop](crate::AuditDecision) reports the difference, unless a later fault accounts for
/// the missing frames of the same cameras. A camera that stops delivering accounts for
/// any number.
pub struct PairingMonitor {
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
    /// Groups that wait for a camera to be on time and the one before them,
    /// oldest first. While settling these are all groups.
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

    pub fn camera_count(&self) -> usize {
        self.offsets.camera_count()
    }

    /// Number of groups since the start, up to and including a faulty one.
    pub const fn received_groups(&self) -> u64 {
        self.received
    }

    /// The groups whose frames are known to belong to one pulse each. The range
    /// starts after the settling groups and is empty until one is confirmed. No
    /// group ever leaves it.
    ///
    /// This is only what the timestamps say. A fault can take it back, see
    /// [`PairingFault::keeps_confirmed`]. Whether a recording may be published also
    /// depends on the counts, see [`PulseRun::judge`](crate::PulseRun::judge).
    pub const fn confirmed(&self) -> Range<u64> {
        self.settling_groups..self.confirmed_end
    }

    pub const fn fault(&self) -> Option<&PairingFault> {
        self.fault.as_ref()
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
            self.camera_count(),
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

        let runs: Vec<LateRun> = (0..self.camera_count())
            .map(|camera| self.late_run(camera))
            .collect();
        let first_open = runs
            .iter()
            .filter(|run| run.groups > 0)
            .map(|run| run.first_group)
            .min();
        if let Some(cause) = self.fault_cause(too_early, &runs) {
            let first = first_open.unwrap_or(index);
            let keeps_confirmed = !too_early && runs.iter().all(LateRun::began_after_on_time);
            if keeps_confirmed {
                self.confirmed_end = self.confirmed_end.max(first);
            }
            let groups = self.open.iter().filter(|group| group.index >= first);
            return Err(PairingFault {
                period_ns: self.rate.period_ns(),
                groups: groups
                    .map(|g| g.evidence(keeps_confirmed && g.index >= self.settling_groups))
                    .collect(),
                missing: self.missing_frames(&runs, too_early, keeps_confirmed),
                cause,
                keeps_confirmed,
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
            self.open.retain(|group| group.index + 1 >= resolved);
        }
        Ok(GroupStatus {
            group: index,
            confirmed: self.confirmed(),
            late,
        })
    }

    /// The uninterrupted late frames of a camera up to now. A last group that
    /// says nothing about the camera is left out.
    fn late_run(&self, camera: usize) -> LateRun {
        let period = i128::from(self.rate.period_ns());
        let drift = i128::from(self.drift_ns);
        let current = self.open.iter().rev();
        let run: Vec<(u64, i128)> = current
            .skip_while(|group| group.frames[camera].phase_ns.is_err())
            .take_while(|group| group.position(camera) == Some(Position::Late))
            .filter_map(|group| Some((group.index, group.frames[camera].phase_ns.ok()?)))
            .collect();
        let mut closest = None;
        let mut recovers = true;
        for &(_, phase_ns) in run.iter().rev() {
            // A slow generator hides a part of the recovery.
            recovers &= closest.is_none_or(|closest: i128| {
                DELAY_RECOVERY * (closest - phase_ns + drift) >= period
            });
            closest = Some(closest.map_or(phase_ns, |closest| closest.min(phase_ns)));
        }
        // A frame that says nothing about its pulse may come after a skip too.
        let last = self.open.back();
        let unknown = last.is_some_and(|group| group.frames[camera].phase_ns.is_err());
        let first_group = run
            .last()
            .map_or(self.received - u64::from(unknown), |&(group, _)| group);
        let mut groups = self.open.iter();
        let before = groups.find(|group| group.index + 1 == first_group);
        let before_ns = before.and_then(|group| group.frames[camera].phase_ns.ok());
        let expected_ns = last.and_then(|group| group.expected_ns);
        let latest_ns = last
            .and_then(|group| group.frames[camera].time_ns)
            .or(run.first().map(|&(_, phase_ns)| phase_ns));
        let drift_since = i128::from(self.received - first_group) * drift;
        let mut closest_ns = i128::MAX;
        let older = run.iter().skip(1).map(|&(_, phase_ns)| Some(phase_ns));
        let mut pairs = run.iter().zip(older.chain([before_ns]));
        // Whether at one place this frame and all later ones came after a pause.
        let skipped_inside = pairs.any(|(&(_, phase_ns), older_ns)| {
            closest_ns = closest_ns.min(phase_ns);
            let known = older_ns.zip(expected_ns);
            known.is_none_or(|(older_ns, expected_ns)| {
                let pause_ns = closest_ns - older_ns;
                let lag_ns = closest_ns - expected_ns;
                100 * pause_ns >= LEAST_PAUSE * period
                    && 100 * (pause_ns + lag_ns) >= LEAST_PAUSE_AND_LAG * period
            })
        });
        LateRun {
            first_group,
            groups: run.len() as u64,
            is_skip: !recovers || run.len() as u64 > self.longest_delay,
            pulses_behind: expected_ns
                .zip(latest_ns)
                .map_or(0, |(expected_ns, latest_ns)| {
                    let lag_ns = latest_ns - expected_ns;
                    let pause_ns = before_ns.map_or(lag_ns, |before_ns| latest_ns - before_ns);
                    *self.rate.periods_in(lag_ns.min(pause_ns)).end()
                }),
            before_was_on_time: before_ns
                .zip(expected_ns)
                .is_none_or(|(before, expected)| 2 * (before - expected - drift_since) < period),
            skipped_inside,
        }
    }

    fn fault_cause(&self, too_early: bool, runs: &[LateRun]) -> Option<PairingFaultCause> {
        if too_early {
            return Some(PairingFaultCause::WrongTimeBase);
        }
        let group = self.open.back()?;
        // Wrong pairing says more about the images than a failed delivery, so
        // it is reported even if both happen in one group.
        let cameras: Vec<usize> = (0..runs.len()).filter(|&c| runs[c].is_skip).collect();
        if let Some(&first) = cameras.first() {
            let pulses = runs[first].pulses_behind;
            let together = (0..runs.len()).all(|camera| {
                let behind = runs[camera].pulses_behind;
                let late = group.position(camera) == Some(Position::Late);
                late && (behind == pulses || !runs[camera].is_skip && behind > pulses)
            });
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
            if runs.iter().any(|run| run.groups > 0) {
                PairingFaultCause::UnexplainedInterval
            } else {
                PairingFaultCause::MissingCamera { cameras }
            }
        })
    }

    /// How many frames each camera may miss, see [`PairingMonitor`]. Every source of
    /// evidence stands for itself: without it the range is wider and never narrower.
    fn missing_frames(
        &self,
        runs: &[LateRun],
        too_early: bool,
        keeps_confirmed: bool,
    ) -> Vec<MissingFrames> {
        let Some(group) = self.open.back() else {
            return Vec::new();
        };
        let has_time = !self.settled_ns.is_empty() && !too_early && keeps_confirmed;
        let cameras = runs.iter().zip(&group.frames).enumerate();
        cameras
            .map(|(camera, (run, frame))| {
                let skipped = u64::from(run.is_skip && !too_early);
                let earlier = self.open.iter().rev().skip(1);
                let before = earlier.map(|group| self.proven_missing(group, camera));
                let before = before.max().unwrap_or(0).max(skipped);
                // The time of the last frame covers the lost deliveries too.
                let at_least = before
                    .saturating_add(frame.lost_deliveries())
                    .max(self.proven_missing(group, camera));
                let at_most = match (frame.delivery, frame.time_ns) {
                    (None, _) => None,
                    (Some(_), None) => Some(at_least),
                    (Some(_), Some(_)) => Some(run.pulses_behind.max(at_least)),
                };
                MissingFrames {
                    camera,
                    at_least,
                    at_most: at_most.filter(|_| has_time),
                }
            })
            .filter(|missing| missing.at_most != Some(0))
            .collect()
    }

    /// Pulses up to this group for which the camera must have left out a frame, because no
    /// delay is as long as the lag of its frame.
    fn proven_missing(&self, group: &Group, camera: usize) -> u64 {
        let times = group.frames[camera].time_ns.zip(group.expected_ns);
        times.map_or(0, |(time_ns, expected_ns)| {
            let periods = self.rate.periods_in(time_ns - expected_ns);
            periods.start().saturating_sub(self.longest_delay)
        })
    }
}

pub(crate) fn saturate(ns: i128) -> i64 {
    i64::try_from(ns).unwrap_or(if ns < 0 { i64::MIN } else { i64::MAX })
}

/// The late frames of a camera in a row, up to its last one.
struct LateRun {
    first_group: u64,
    groups: u64,
    /// The lag does not end the way a delay does.
    is_skip: bool,
    /// Most pulses since the camera was on time for which it can have delivered no
    /// frame. A delay may be a part of them.
    pulses_behind: u64,
    /// The frame before the run is on time even when measured with the expected
    /// time of now.
    before_was_on_time: bool,
    /// The camera paused before or in the run as it does when it skips a pulse.
    /// If the run is a skip, but this is not so, the pulse was skipped before.
    skipped_inside: bool,
}

impl LateRun {
    /// Whether the camera was on time before the run, so that a skip lies inside
    /// it. Otherwise it may have skipped a pulse long before.
    fn began_after_on_time(&self) -> bool {
        self.groups == 0 || self.before_was_on_time && (self.skipped_inside || !self.is_skip)
    }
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
    /// The same whatever the delivery number is, if the clock advanced.
    time_ns: Option<i128>,
}

impl Frame {
    fn new(
        delivery: Option<Delivery>,
        before: Option<Delivery>,
        phase_ns: impl Fn(u64) -> i128,
    ) -> Self {
        let time = |delivery: Option<Delivery>| delivery?.timestamp_ns.filter(|&ns| ns > 0);
        let interval_ns = time(delivery)
            .zip(time(before))
            .map(|(now, then)| saturate(i128::from(now) - i128::from(then)));
        let consecutive = |delivery: Delivery| {
            before.is_none_or(|b| b.number.checked_add(1) == Some(delivery.number))
        };
        let time_ns = time(delivery)
            .filter(|_| interval_ns.is_none_or(|ns| ns > 0))
            .map(&phase_ns);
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
            time_ns,
        }
    }

    /// Deliveries that the driver counted but did not hand over.
    fn lost_deliveries(&self) -> u64 {
        let numbers = self.before.zip(self.delivery);
        numbers.map_or(0, |(before, now)| {
            now.number.saturating_sub(before.number).saturating_sub(1)
        })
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
