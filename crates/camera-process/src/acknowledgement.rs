use std::{
    sync::{
        Arc,
        mpsc::{Receiver, RecvTimeoutError},
    },
    time::{Duration, Instant},
};

use cam_recorder_camera_protocol::{CameraError, FromCameras};

use crate::{Cameras, hardware::Hardware, outbox::Outbox};

#[derive(Debug)]
pub enum Command {
    Pulse(Duration),
    Lower,
}

/// Switches the acknowledgement output on a thread of its own, so that neither a
/// camera setting nor an image delays it.
///
/// This side ends the pulse, because the output must not stay high when the
/// recorder is slow. Ends with the last sender of commands, with the output low.
pub fn serve<C: Cameras>(hardware: &Arc<Hardware<C>>, commands: &Receiver<Command>, out: &Outbox) {
    let mut lower_at: Option<Instant> = None;
    loop {
        let command = match lower_at {
            None => commands.recv().map_err(|_| RecvTimeoutError::Disconnected),
            Some(at) => commands.recv_timeout(at.saturating_duration_since(Instant::now())),
        };
        match command {
            Ok(Command::Pulse(_)) if lower_at.is_some() => {
                let text = "the acknowledgement is still high from an earlier pulse";
                let error = CameraError::NotPossibleNow(text.to_owned());
                out.send(FromCameras::AcknowledgementRaised(Err(error)));
            }
            Ok(Command::Pulse(length)) => {
                let raised = hardware.raise_acknowledgement();
                // A failed attempt can have raised it as well.
                let length = if raised.is_ok() {
                    length
                } else {
                    Duration::ZERO
                };
                lower_at = Instant::now().checked_add(length);
                out.send(FromCameras::AcknowledgementRaised(raised));
            }
            Ok(Command::Lower) | Err(RecvTimeoutError::Timeout) => {
                lower_at = None;
                let lowered = hardware.acknowledge(false);
                out.send(FromCameras::AcknowledgementLowered(lowered));
            }
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}
