//! Open cameras while they are used.

use std::{collections::BTreeMap, thread, time::Instant};

use basler_framegrabber::{
    Count, Counter, Error, ImageLayout,
    parameter::{
        FRONT_INPUTS, FRONT_OUTPUT_1, FrontOutput, MISSING_CAMERA_FRAME_RESPONSE,
        TRIGGER_EXCEEDED_PERIOD_LIMITS, TRIGGER_STATE, TriggerState,
    },
};
use cam_recorder_camera_process::{Cameras, CapturedImage, ImageFacts, LinkErrorCounts};
use cam_recorder_camera_protocol::{CameraCounters, CameraError, CounterReading, FailedImage};
use cam_recorder_model::CameraName;

use crate::{
    driver::{HIGH_REFERENCE, ground_trigger_output, stop_generators},
    error::Channels,
    grabber::{FRONT_CONNECTOR, FrameGrabber, GrabbedImage},
};

/// Front input 0 receives the recording requests.
const RECORDING_REQUEST: u32 = 1 << 0;

/// Buffer count and image layout approved together at open, by DMA channel.
pub type Buffers = BTreeMap<u32, (u32, ImageLayout)>;

pub struct RealCameras<G> {
    grabber: G,
    channels: Channels,
    /// The channel whose generator all cameras listen to.
    generator: u32,
    buffers: Buffers,
}

impl<G: FrameGrabber> RealCameras<G> {
    pub fn new(grabber: G, channels: Channels, generator: u32, buffers: Buffers) -> Self {
        Self {
            buffers,
            grabber,
            channels,
            generator,
        }
    }

    fn channel(&self, camera: CameraName) -> Result<u32, CameraError> {
        let channel = self.channels.of(camera);
        channel.ok_or_else(|| CameraError::NotPossibleNow(format!("{camera} is not open")))
    }

    fn named<T>(&self, result: Result<T, Error>) -> Result<T, CameraError> {
        result.map_err(|error| self.channels.error(error))
    }

    fn count(&self, channel: u32, counter: Counter) -> CounterReading {
        self.reading(
            self.grabber.counter(channel, counter),
            |count| match count {
                Count::Valid(count) => CounterReading::Value(count.into()),
                Count::Overflowed => CounterReading::Overflowed,
            },
        )
    }

    /// A counter that cannot be read is not an error of the capture.
    fn reading<T>(
        &self,
        result: Result<T, Error>,
        known: impl FnOnce(T) -> CounterReading,
    ) -> CounterReading {
        let unavailable = |error| CounterReading::unavailable(self.channels.error(error), None);
        result.map_or_else(unavailable, known)
    }
}

/// Each DMA channel has its own camera and stream locks. Checked starts
/// can share the hold on the stopped generator. Only the caller starts
/// pulses, after all channels have succeeded and the baseline is known.
fn on_channels<T: Copy + Send>(
    mut channels: impl Iterator<Item = T>,
    call: impl Fn(T) -> Result<(), Error> + Sync,
) -> Result<(), Error> {
    let Some(first) = channels.next() else {
        return Ok(());
    };
    let call = &call;
    thread::scope(|scope| {
        // At most three helpers on the quad board. None run during capture.
        let helpers: Vec<_> = channels
            .map(|channel| {
                thread::Builder::new()
                    .name("camera acquisition".into())
                    .spawn_scoped(scope, move || call(channel))
                    .map_err(|_| channel)
            })
            .collect();
        let mut result = call(first);
        // Keep the first error in DMA order. A failed start still needs a
        // stop on every channel, so finish even the calls we could not spawn.
        for helper in helpers {
            let next = match helper {
                Ok(thread) => thread
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
                Err(channel) => call(channel),
            };
            result = result.and(next);
        }
        result
    })
}

impl<G: FrameGrabber> Cameras for RealCameras<G> {
    type Image<'a> = RealImage<'a, G>;

    fn start_acquisition(&self) -> Result<(), CameraError> {
        self.named(on_channels(
            self.buffers.iter(),
            |(&channel, &(count, layout))| self.grabber.start_checked(channel, count, layout),
        ))
    }

    fn stop_acquisition(&self) -> Result<(), CameraError> {
        self.named(on_channels(self.channels.all(), |channel| {
            self.grabber.stop(channel)
        }))
    }

    fn start_triggers(&self) -> Result<(), CameraError> {
        let active = TriggerState::Active;
        self.named(self.grabber.write(self.generator, TRIGGER_STATE, active))
    }

    fn stop_triggers(&self) -> Result<(), CameraError> {
        self.named(stop_generators(&self.grabber, Some(self.generator)))
    }

    fn wait_image(
        &self,
        camera: CameraName,
        deadline: Instant,
    ) -> Result<Option<Self::Image<'_>>, FailedImage> {
        let image = self.grabber.wait_image(self.channel(camera)?, deadline);
        let image = image.map_err(|error| self.channels.failed_image(error))?;
        Ok(image.map(|image| RealImage {
            image,
            channels: &self.channels,
        }))
    }

    fn waiting_images(&self, camera: CameraName) -> Result<u64, CameraError> {
        self.named(self.grabber.waiting(self.channel(camera)?))
    }

    fn lost_images(&self, camera: CameraName) -> Result<u64, CameraError> {
        self.named(self.grabber.lost(self.channel(camera)?))
    }

    fn pulse_count(&self) -> Result<u64, CameraError> {
        match self.named(self.grabber.counter(self.generator, Counter::PulsesOut))? {
            Count::Valid(count) => Ok(count.into()),
            Count::Overflowed => Err(CameraError::failed("the counter of the pulses overflowed")),
        }
    }

    fn counters(&self, camera: CameraName) -> CameraCounters {
        let channel = match self.channel(camera) {
            Ok(channel) => channel,
            Err(error) => return CameraCounters::unavailable(error),
        };
        let flag = |parameter| {
            let flag = self.grabber.read(channel, parameter);
            self.reading(flag, |flag: bool| CounterReading::Value(flag.into()))
        };
        // The generator of any other channel is idle. What the board counts there says
        // nothing about its camera.
        let of_generator = |reading: CounterReading| {
            if channel == self.generator {
                reading
            } else {
                reading.of_idle_generator()
            }
        };
        CameraCounters {
            packet_buffer_overflows: self.count(channel, Counter::PacketBufferOverflows),
            frames_lost: self.count(channel, Counter::FramesLost),
            frames_corrupt: self.count(channel, Counter::FramesCorrupt),
            trigger_acks_missing: self.count(channel, Counter::TriggerAcksMissing),
            triggers_skipped: self.count(channel, Counter::TriggersSkipped),
            errors_corrected: self.count(channel, Counter::ErrorsCorrected),
            errors_uncorrected: self.count(channel, Counter::ErrorsUncorrected),
            crc_errors: self.count(channel, Counter::CrcErrors),
            period_limit_exceeded: flag(TRIGGER_EXCEEDED_PERIOD_LIMITS),
            pulses_in: self.count(channel, Counter::PulsesIn),
            pulses_out: of_generator(self.count(channel, Counter::PulsesOut)),
            missed_triggers: of_generator(
                self.reading(self.grabber.missed_events(channel), CounterReading::Value),
            ),
            missing_response: of_generator(flag(MISSING_CAMERA_FRAME_RESPONSE)),
        }
    }

    fn link_errors(&self, camera: CameraName) -> Result<LinkErrorCounts, CameraError> {
        let counts = self.named(self.grabber.link_errors(self.channel(camera)?))?;
        let counts = counts.into_iter();
        Ok(counts
            .map(|(counter, count)| (counter.to_owned(), self.named(count)))
            .collect())
    }

    fn front_input(&self) -> Result<bool, CameraError> {
        let inputs = self.named(self.grabber.read(FRONT_CONNECTOR, FRONT_INPUTS))?;
        Ok(inputs & RECORDING_REQUEST != 0)
    }

    /// High means that the output follows front input 1, which is wired high. The board
    /// has no constant high level to select.
    fn set_acknowledgement(&self, high: bool) -> Result<(), CameraError> {
        let signal = if high {
            FrontOutput::FrontInput1
        } else {
            FrontOutput::Ground
        };
        self.named(self.grabber.write(FRONT_CONNECTOR, FRONT_OUTPUT_1, signal))?;
        if high
            && self.named(self.grabber.read(FRONT_CONNECTOR, FRONT_INPUTS))? & HIGH_REFERENCE == 0
        {
            return Err(CameraError::failed(
                "Front GPI1 known-high reference is low, so the acknowledgement is low as well",
            ));
        }
        Ok(())
    }

    fn ground_trigger_output(&self) -> Result<(), CameraError> {
        self.named(ground_trigger_output(&self.grabber))
    }

    fn close(self) -> Result<(), CameraError> {
        let closed = self.grabber.close();
        closed.map_err(|error| self.channels.error(error))
    }
}

pub struct RealImage<'a, G: FrameGrabber> {
    image: G::Image<'a>,
    channels: &'a Channels,
}

impl<G: FrameGrabber> CapturedImage for RealImage<'_, G> {
    fn facts(&self) -> ImageFacts {
        let frame = self.image.frame();
        ImageFacts {
            number: frame.number,
            // Opening refuses any other clock than one of 1 GHz.
            transferred_ns: frame.ticks,
            missing_before: frame.missing_before,
            lost: frame.lost_since_start,
        }
    }

    fn pixels(&self) -> &[u8] {
        self.image.raw()
    }

    fn release(self) -> Result<(), CameraError> {
        let released = self.image.release();
        released.map_err(|error| self.channels.error(error))
    }
}
