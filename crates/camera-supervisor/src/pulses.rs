use cam_recorder_camera_protocol::{CameraError, FromCameras};

/// Whether pulses can come, from what the recorder has asked for and what has arrived.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pulses {
    /// A request to start has no answer yet.
    starting: bool,
    /// From the answer to a start until they are known to be off.
    running: bool,
}

impl Pulses {
    pub fn may_run(self) -> bool {
        self.starting || self.running
    }

    pub fn starting(&mut self) {
        self.starting = true;
    }

    pub fn note(&mut self, message: &FromCameras) {
        match message {
            FromCameras::Started(result) => {
                self.starting = false;
                match result {
                    Ok(_) => self.running = true,
                    // Nothing was tried, so an earlier capture goes on.
                    Err(CameraError::NotPossibleNow(_)) => {}
                    Err(_) => self.running = false,
                }
            }
            // The process stops them itself then, and ends if it cannot.
            FromCameras::Fault(_) => self.running = false,
            FromCameras::Stopped(Ok(end)) => self.running &= end.triggers_stopped.is_err(),
            FromCameras::Stopped(Err(_)) => self.running = false,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use cam_recorder_camera_protocol::{
        BoundaryReading, CaptureEnd, CaptureStart, QuietBoundaries,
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
        FromCameras::Stopped(Ok(CaptureEnd {
            triggers_stopped,
            boundaries: boundaries(),
            lost: BTreeMap::new(),
            has_last_counters: true,
            acquisition_stopped: Ok(()),
        }))
    }

    #[test]
    fn pulses_can_come_from_the_request_until_they_are_known_to_be_off() {
        let refused = || CameraError::NotPossibleNow("synthetic".to_owned());
        let started = || {
            FromCameras::Started(Ok(CaptureStart {
                boundaries: boundaries(),
                has_first_images: true,
            }))
        };
        for (messages, may_run) in [
            (vec![], true),
            (vec![started()], true),
            (
                vec![started(), FromCameras::PoolTaken { handover: 1 }],
                true,
            ),
            (vec![started(), stopped(Err(failed()))], true),
            (vec![started(), stopped(Ok(()))], false),
            (vec![started(), FromCameras::Fault(failed().into())], false),
            (vec![FromCameras::Started(Err(failed()))], false),
            // No capture was there before.
            (vec![FromCameras::Started(Err(refused()))], false),
        ] {
            let mut pulses = Pulses::default();
            assert!(!pulses.may_run());
            pulses.starting();
            for message in &messages {
                pulses.note(message);
            }
            assert_eq!(pulses.may_run(), may_run, "{messages:?}");
        }
        // A second start that was not tried does not end the first one.
        let mut pulses = Pulses::default();
        pulses.starting();
        pulses.note(&started());
        pulses.starting();
        pulses.note(&FromCameras::Started(Err(refused())));
        assert!(pulses.may_run());
    }
}
