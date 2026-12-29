use cam_recorder_camera_protocol::{CameraError, FromCameras};

/// Tracks attempts where reports arrive, before they can change how the
/// watchdog measures progress or be handed to the recorder.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pulses {
    latest: u64,
    starting: bool,
    stopping: bool,
    capture: Capture,
    /// A rejected second Start does not reset the running capture's notice.
    slot_wait: Option<u64>,
    /// The answer to a stop comes before these readings. The recorder can
    /// already have asked for the next start when they arrive.
    links: Option<u64>,
    running: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Capture {
    #[default]
    Idle,
    Active(u64),
    /// The delivery thread has ended. Its observers can still report.
    Faulted(u64),
    /// No more reports, but another stop can finish the acquisition.
    RetryStop(u64),
}

impl Pulses {
    pub fn may_run(self) -> bool {
        self.starting || self.running
    }

    pub fn starting(&mut self) -> u64 {
        self.latest = self
            .latest
            .checked_add(1)
            .expect("too many starts in one process");
        self.starting = true;
        self.latest
    }

    pub fn stopping(&mut self) {
        self.stopping = true;
    }

    /// The first groups and readings can precede Started. If an earlier
    /// capture still runs, only that one can send them.
    pub fn delivering(self) -> Option<u64> {
        match self.capture {
            Capture::Active(id) => Some(id),
            Capture::Idle if self.starting => Some(self.latest),
            _ => None,
        }
    }

    fn reading(self) -> Option<u64> {
        match self.capture {
            Capture::Faulted(id) => Some(id),
            _ => self.delivering(),
        }
    }

    pub fn note(&mut self, message: &FromCameras) -> Result<(), &'static str> {
        use FromCameras::*;
        match message {
            LinkErrors(id, _) if self.links == Some(*id) => self.links = None,
            LinkErrors(..) => return Err("link errors for the wrong capture"),
            // These do not wait for link errors.
            AcknowledgementRaised(_) | AcknowledgementLowered(_) | PoolTaken { .. } => {}
            _ if self.links.is_some() => {
                return Err("a message outside the expected order after a stop");
            }
            Started(id, result) => {
                if !self.starting || *id != self.latest {
                    return Err("a start answer for the wrong capture");
                }
                match result {
                    Ok(_) if self.capture == Capture::Idle => {
                        self.capture = Capture::Active(*id);
                        self.running = true;
                    }
                    Err(CameraError::NotPossibleNow(_)) => {}
                    Err(_) if self.capture == Capture::Idle => self.running = false,
                    _ => return Err("a second start while a capture was running"),
                }
                self.starting = false;
            }
            Stopped(id, result) => {
                if !self.stopping || self.starting {
                    return Err("an unexpected stop answer");
                }
                match (self.capture, result) {
                    (
                        Capture::Active(active)
                        | Capture::Faulted(active)
                        | Capture::RetryStop(active),
                        Ok(end),
                    ) if active == *id => {
                        self.capture = if end.acquisition_stopped.is_ok() {
                            Capture::Idle
                        } else {
                            Capture::RetryStop(*id)
                        };
                        self.running &= end.triggers_stopped.is_err();
                        self.links = Some(*id);
                    }
                    (Capture::Idle, Err(_)) if *id == self.latest => {}
                    _ => return Err("a stop answer for the wrong capture"),
                }
                self.stopping = false;
            }
            Fault(id, _) => {
                if self.capture != Capture::Active(*id) {
                    return Err("a fault outside its capture");
                }
                self.capture = Capture::Faulted(*id);
                // The process stops pulses itself then, and ends if it cannot.
                self.running = false;
            }
            SlotWait(id) => {
                if self.delivering() != Some(*id) {
                    return Err("a slot wait outside its capture");
                }
                if self.slot_wait == Some(*id) {
                    return Err("a second slot wait in one capture");
                }
                self.slot_wait = Some(*id);
            }
            Group(id, _) | BoundaryFound { capture: id, .. } => {
                if self.delivering() != Some(*id) {
                    return Err("image delivery outside its capture");
                }
            }
            Counters(id, _)
            | Pulses(id, _)
            | Input(id, _)
            | InputFailed(id, _)
            | InputPaused { capture: id, .. } => {
                if self.reading() != Some(*id) {
                    return Err("a reading outside its capture");
                }
            }
            Surveyed(_) | Opened(_) | PoolReturned { .. } | Closed(_) | CleanedUp(_) | Found(_) => {
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use cam_recorder_camera_protocol::{
        BoundaryReading, CaptureEnd, CaptureStart, CounterReport, MonotonicNanos, PulseReading,
        QuietBoundaries, Switched,
    };

    use super::*;

    fn boundaries() -> QuietBoundaries {
        QuietBoundaries {
            earlier: None,
            later: BoundaryReading {
                pulse_count: Ok(7),
                cameras: BTreeMap::new(),
            },
            is_complete: true,
            is_none_on_its_way: true,
        }
    }

    fn failed() -> CameraError {
        CameraError::Failed("synthetic".to_owned())
    }

    fn stopped(triggers_stopped: Result<(), CameraError>) -> FromCameras {
        FromCameras::Stopped(
            1,
            Ok(CaptureEnd {
                triggers_stopped,
                boundaries: boundaries(),
                lost: BTreeMap::new(),
                has_last_counters: true,
                acquisition_stopped: Ok(()),
            }),
        )
    }

    fn started(id: u64) -> FromCameras {
        FromCameras::Started(
            id,
            Ok(CaptureStart {
                boundaries: boundaries(),
                has_first_images: true,
            }),
        )
    }

    fn refused() -> CameraError {
        CameraError::NotPossibleNow("synthetic".to_owned())
    }

    #[test]
    fn pulses_can_come_from_the_request_until_they_are_known_to_be_off() {
        for (messages, may_run) in [
            (vec![], true),
            (vec![started(1)], true),
            (
                vec![started(1), FromCameras::PoolTaken { handover: 1 }],
                true,
            ),
            (vec![started(1), stopped(Err(failed()))], true),
            (vec![started(1), stopped(Ok(()))], false),
            (
                vec![started(1), FromCameras::Fault(1, failed().into())],
                false,
            ),
            (vec![FromCameras::Started(1, Err(failed()))], false),
            // No capture was there before.
            (vec![FromCameras::Started(1, Err(refused()))], false),
        ] {
            let mut pulses = Pulses::default();
            assert!(!pulses.may_run());
            pulses.starting();
            for message in &messages {
                if matches!(message, FromCameras::Stopped(..)) {
                    pulses.stopping();
                }
                pulses.note(message).unwrap();
            }
            assert_eq!(pulses.may_run(), may_run, "{messages:?}");
        }
    }

    #[test]
    fn a_stop_queued_behind_a_refused_start_still_belongs_to_the_running_capture() {
        let mut pulses = Pulses::default();
        pulses.starting();
        pulses.note(&started(1)).unwrap();
        pulses.starting();
        pulses.stopping();
        assert_eq!(pulses.delivering(), Some(1));
        pulses
            .note(&FromCameras::Started(2, Err(refused())))
            .unwrap();
        assert!(pulses.may_run());
        pulses.note(&stopped(Ok(()))).unwrap();
        assert!(!pulses.may_run());

        pulses.starting();
        let switched = Switched {
            started: MonotonicNanos(1),
            completed: MonotonicNanos(2),
        };
        pulses
            .note(&FromCameras::AcknowledgementLowered(Ok(switched)))
            .unwrap();
        let links = FromCameras::LinkErrors(1, BTreeMap::new());
        assert!(
            pulses
                .note(&FromCameras::LinkErrors(3, BTreeMap::new()))
                .is_err()
        );
        pulses.note(&links).unwrap();
        assert!(pulses.note(&links).is_err());
        pulses.note(&started(3)).unwrap();
    }

    #[test]
    fn a_fault_ends_delivery_but_the_observers_and_stop_still_report() {
        let mut pulses = Pulses::default();
        pulses.starting();
        pulses.note(&started(1)).unwrap();
        pulses
            .note(&FromCameras::Fault(1, failed().into()))
            .unwrap();
        assert_eq!(pulses.delivering(), None);
        pulses.starting();
        assert_eq!(pulses.delivering(), None);
        pulses.note(&FromCameras::Input(1, vec![])).unwrap();
        pulses
            .note(&FromCameras::Started(2, Err(refused())))
            .unwrap();
        assert_eq!(pulses.delivering(), None);
        pulses.stopping();
        let at = MonotonicNanos(1);
        pulses
            .note(&FromCameras::Pulses(
                1,
                PulseReading {
                    began: at,
                    ended: at,
                    count: Ok(1),
                },
            ))
            .unwrap();
        pulses
            .note(&FromCameras::Counters(
                1,
                CounterReport {
                    at,
                    cameras: BTreeMap::new(),
                },
            ))
            .unwrap();
        pulses.note(&stopped(Ok(()))).unwrap();
        pulses
            .note(&FromCameras::LinkErrors(1, BTreeMap::new()))
            .unwrap();
        pulses.starting();
        assert_eq!(pulses.delivering(), Some(3));
    }

    #[test]
    fn a_stop_queued_during_a_failed_start_gets_an_answer_for_that_attempt() {
        let mut pulses = Pulses::default();
        pulses.starting();
        pulses.stopping();
        pulses
            .note(&FromCameras::Started(1, Err(refused())))
            .unwrap();
        pulses
            .note(&FromCameras::Stopped(1, Err(refused())))
            .unwrap();
        assert_eq!(pulses.delivering(), None);
        assert!(!pulses.may_run());
    }

    #[test]
    fn only_a_second_stop_can_finish_an_acquisition_that_did_not_stop() {
        let mut pulses = Pulses::default();
        pulses.starting();
        pulses.note(&started(1)).unwrap();
        pulses.stopping();
        let mut first = stopped(Ok(()));
        let FromCameras::Stopped(_, Ok(end)) = &mut first else {
            unreachable!()
        };
        end.acquisition_stopped = Err(failed());
        pulses.note(&first).unwrap();
        pulses
            .note(&FromCameras::LinkErrors(1, BTreeMap::new()))
            .unwrap();
        pulses.starting();
        assert_eq!(pulses.delivering(), None);
        pulses
            .note(&FromCameras::Started(2, Err(refused())))
            .unwrap();
        pulses.stopping();
        pulses.note(&stopped(Ok(()))).unwrap();
    }

    #[test]
    fn a_slot_wait_belongs_to_one_delivery_thread_even_before_start_answers() {
        let mut pulses = Pulses::default();
        let wait = FromCameras::SlotWait;
        assert!(pulses.note(&wait(1)).is_err());
        pulses.starting();
        pulses.note(&wait(1)).unwrap();
        pulses.note(&started(1)).unwrap();
        assert!(pulses.note(&wait(1)).is_err());
        pulses.starting();
        assert!(pulses.note(&wait(2)).is_err());
        pulses
            .note(&FromCameras::Started(2, Err(refused())))
            .unwrap();
        assert!(pulses.note(&wait(1)).is_err());
        pulses.stopping();
        pulses.note(&stopped(Ok(()))).unwrap();
        pulses
            .note(&FromCameras::LinkErrors(1, BTreeMap::new()))
            .unwrap();
        pulses.starting();
        assert!(pulses.note(&wait(1)).is_err());
        pulses.note(&started(3)).unwrap();
        pulses.note(&wait(3)).unwrap();
        assert!(pulses.note(&wait(3)).is_err());
    }

    #[test]
    fn a_baseline_retry_accepts_early_readings_only_from_the_new_attempt() {
        let mut pulses = Pulses::default();
        assert_eq!(pulses.starting(), 1);
        pulses
            .note(&FromCameras::Started(
                1,
                Err(CameraError::UnsettledBaseline),
            ))
            .unwrap();
        assert_eq!(pulses.starting(), 2);
        let at = MonotonicNanos(1);
        let counters = |id| {
            FromCameras::Counters(
                id,
                CounterReport {
                    at,
                    cameras: BTreeMap::new(),
                },
            )
        };
        pulses.note(&counters(2)).unwrap();
        let stale = [
            started(1),
            stopped(Ok(())),
            FromCameras::Fault(1, failed().into()),
            counters(1),
            FromCameras::Pulses(
                1,
                PulseReading {
                    began: at,
                    ended: at,
                    count: Ok(1),
                },
            ),
            FromCameras::Input(1, vec![]),
            FromCameras::InputPaused {
                capture: 1,
                from: at,
                to: at,
            },
            FromCameras::InputFailed(1, failed()),
            FromCameras::SlotWait(1),
            FromCameras::BoundaryFound {
                capture: 1,
                request: 7,
            },
        ];
        for message in &stale {
            assert!(pulses.note(message).is_err(), "{message:?}");
            assert!(pulses.may_run());
        }
        pulses.note(&started(2)).unwrap();
        pulses.stopping();
        for message in &stale {
            assert!(pulses.note(message).is_err(), "{message:?}");
            assert!(pulses.may_run());
        }
    }
}
