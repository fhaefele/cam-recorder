use std::{
    sync::mpsc::{Receiver, RecvTimeoutError},
    time::{Duration, Instant},
};

use cam_recorder_camera_protocol::{FromCameras, SwitchError};

use crate::{
    outbox::Outbox,
    outputs::{NotOn, Output, Outputs},
};

#[derive(Debug)]
pub enum Command {
    Pulse(Duration),
    /// Ends the current pulse, if there is one.
    Lower,
    /// Ends the current pulse and the thread.
    End,
}

/// Switches the acknowledgement output on a thread of its own, so that neither a
/// camera setting nor an image delays it.
///
/// This side ends the pulse, because the output must not stay high when the
/// recorder is slow. Every pulse that was tried is reported as lowered exactly
/// once.
pub fn serve(outputs: &Outputs, commands: &Receiver<Command>, out: &Outbox) {
    let mut lower_at: Option<Instant> = None;
    loop {
        let command = match lower_at {
            None => commands.recv().map_err(|_| RecvTimeoutError::Disconnected),
            Some(at) => commands.recv_timeout(at.saturating_duration_since(Instant::now())),
        };
        match command {
            Ok(Command::Pulse(length)) => match outputs.turn_on(Output::Acknowledgement) {
                Ok(raised) => {
                    lower_at = Instant::now().checked_add(length);
                    out.send(FromCameras::AcknowledgementRaised(Ok(raised)));
                }
                Err(NotOn::Refused(error)) => {
                    out.send(FromCameras::AcknowledgementRaised(Err(SwitchError {
                        error,
                        timing: None,
                    })));
                }
                Err(NotOn::Failed { failure, off }) => {
                    out.send(FromCameras::AcknowledgementRaised(Err(failure)));
                    out.send(FromCameras::AcknowledgementLowered(*off));
                }
            },
            Ok(Command::Lower | Command::End) | Err(_) => {
                if lower_at.take().is_some() {
                    let lowered = outputs.turn_off(Output::Acknowledgement);
                    out.send(FromCameras::AcknowledgementLowered(lowered));
                }
                if let Ok(Command::End) | Err(RecvTimeoutError::Disconnected) = command {
                    return;
                }
            }
        }
    }
}
