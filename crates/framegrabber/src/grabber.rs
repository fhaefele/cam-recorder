//! What this program needs from the frame grabber. Tests put a fake in its place.

use std::{
    io, thread,
    time::{Duration, Instant},
};

use basler_framegrabber::{
    APPLET, Board, Camera, Count, Counter, Error, Frame, Image, ImageLayout, OpenFailure,
    Parameter, Result, Wait,
    parameter::{Limits, Number, Setting},
};
use cam_recorder_camera_protocol::{BoardConnection, BoardFacts, CameraError};
use cam_recorder_images::phases;

use crate::gpio_bank::{self, GpioBank};

/// The front inputs and outputs belong to the whole board. Every channel reaches
/// them, also one without a camera.
pub const FRONT_CONNECTOR: u32 = 0;

/// Independent calls on an already connected board. Each DMA channel has
/// its own camera and stream locks. Finish every call before returning the
/// results in input order, even when one channel fails.
pub fn on_channels<T: Copy + Send, R: Send>(
    mut channels: impl Iterator<Item = T>,
    call: impl Fn(T) -> R + Sync,
) -> Vec<R> {
    let Some(first) = channels.next() else {
        return Vec::new();
    };
    let call = &call;
    thread::scope(|scope| {
        // At most three helpers on the quad board. None run during capture.
        let helpers: Vec<_> = channels
            .map(|channel| {
                thread::Builder::new()
                    .name("camera channel".into())
                    .spawn_scoped(scope, move || call(channel))
                    .map_err(|_| channel)
            })
            .collect();
        let mut results = Vec::with_capacity(1 + helpers.len());
        results.push(call(first));
        for helper in helpers {
            results.push(match helper {
                Ok(thread) => thread
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
                // Thread creation failed. Run the same call on the caller.
                Err(channel) => call(channel),
            });
        }
        results
    })
}

/// The board in this computer. A process can open it once.
pub trait Installation: Send + 'static {
    type Grabber: FrameGrabber;

    /// [`Board::open_parallel`] connects eligible pairs concurrently.
    fn open_parallel(
        &self,
        board_serial: Option<&str>,
        cameras: &[String],
    ) -> std::result::Result<Self::Grabber, OpenFailure>;

    /// Emergency cleanup uses [`Board::open`] without starting helpers.
    fn open_for_cleanup(&self) -> std::result::Result<Self::Grabber, OpenFailure>;

    /// [`Board::scan`] returns the identities separately from the unconnected board.
    fn scan(&self) -> std::result::Result<(Self::Grabber, Vec<Camera>), OpenFailure>;

    /// The electrical settings of the front connector. The board keeps them, and only
    /// a tool of the vendor can read them. After `longest` they are unknown.
    fn front_gpio_bank(
        &self,
        board_index: u64,
        longest: Duration,
    ) -> std::result::Result<GpioBank, CameraError>;

    /// How the board is connected to the computer.
    fn connection(&self) -> io::Result<BoardConnection>;
}

/// A type of the library's parameters, whose readings can be kept.
pub trait Readable: Setting<Reading: Clone + Send + 'static> + 'static {}
impl<T: Setting<Reading: Clone + Send + 'static> + 'static> Readable for T {}

/// The methods of [`Board`], which describes them.
pub trait FrameGrabber: Send + Sync + Sized + 'static {
    type Image<'a>: GrabbedImage
    where
        Self: 'a;

    fn board(&self) -> BoardFacts;
    fn cameras(&self) -> Vec<Camera>;
    fn read<T: Readable, A>(&self, channel: u32, parameter: Parameter<T, A>) -> Result<T::Reading>;
    fn write<T: Readable>(&self, channel: u32, parameter: Parameter<T>, value: T) -> Result<()>;
    fn limits<T: Number + 'static>(
        &self,
        channel: u32,
        parameter: Parameter<T>,
    ) -> Result<Limits<T>>;
    /// The description of its settings that the camera brings along, an XML document.
    fn camera_xml(&self, channel: u32) -> Result<Vec<u8>>;
    fn clock_hz(&self, channel: u32) -> Result<u64>;
    fn counter(&self, channel: u32, counter: Counter) -> Result<Count>;
    /// The counters of a camera by name. [`Board::link_errors`] refuses this while a
    /// generator runs, but does not notice an image that is still transferred.
    fn link_errors(&self, channel: u32) -> Result<Vec<(&'static str, Result<u64>)>>;
    fn count_missed_events(&self, channel: u32) -> Result<()>;
    fn missed_events(&self, channel: u32) -> Result<u64>;
    fn start_checked(&self, channel: u32, buffers: u32, expected: ImageLayout) -> Result<()>;
    fn stop(&self, channel: u32) -> Result<()>;
    /// `None` at the deadline.
    fn wait_image(
        &self,
        channel: u32,
        deadline: Instant,
        period: Duration,
    ) -> Result<Option<Self::Image<'_>>>;
    fn waiting(&self, channel: u32) -> Result<u64>;
    fn lost(&self, channel: u32) -> Result<u64>;
    fn close(self) -> Result<()>;
}

pub trait GrabbedImage: Send + Sync {
    fn frame(&self) -> Frame;
    /// As the board wrote it.
    fn raw(&self) -> &[u8];
    fn release(self) -> Result<()>;
}

/// The only board of this computer.
pub struct InstalledBoard;

impl Installation for InstalledBoard {
    type Grabber = Board;

    fn open_parallel(
        &self,
        board_serial: Option<&str>,
        cameras: &[String],
    ) -> std::result::Result<Board, OpenFailure> {
        phases::measure("board-open", None, || {
            Board::open_parallel(board_serial, cameras)
        })
    }

    fn open_for_cleanup(&self) -> std::result::Result<Board, OpenFailure> {
        phases::measure("board-open", None, || Board::open(None, &[]))
    }

    fn scan(&self) -> std::result::Result<(Board, Vec<Camera>), OpenFailure> {
        phases::measure("board-scan", None, || Board::scan(None))
    }

    fn front_gpio_bank(
        &self,
        board_index: u64,
        longest: Duration,
    ) -> std::result::Result<GpioBank, CameraError> {
        // Such a program opens no board, so it must not reach one through the tool either.
        if !cfg!(feature = "sdk") {
            return Err(CameraError::failed("built without the Framegrabber SDK"));
        }
        phases::measure("board-gpio-read", None, || {
            gpio_bank::read(board_index, longest)
        })
    }

    fn connection(&self) -> io::Result<BoardConnection> {
        BoardConnection::read()
    }
}

impl FrameGrabber for Board {
    type Image<'a> = Image<'a>;

    fn board(&self) -> BoardFacts {
        BoardFacts {
            serial: self.serial.clone(),
            model: self.model.clone(),
            applet: APPLET.to_owned(),
            sdk_version: self.version.clone(),
        }
    }

    fn cameras(&self) -> Vec<Camera> {
        self.cameras().cloned().collect()
    }

    fn read<T: Readable, A>(&self, channel: u32, parameter: Parameter<T, A>) -> Result<T::Reading> {
        self.read(channel, parameter)
    }

    fn write<T: Readable>(&self, channel: u32, parameter: Parameter<T>, value: T) -> Result<()> {
        self.write(channel, parameter, value).map(drop)
    }

    fn limits<T: Number + 'static>(
        &self,
        channel: u32,
        parameter: Parameter<T>,
    ) -> Result<Limits<T>> {
        self.limits(channel, parameter)
    }

    fn camera_xml(&self, channel: u32) -> Result<Vec<u8>> {
        self.camera_xml(channel)
    }

    fn clock_hz(&self, channel: u32) -> Result<u64> {
        self.frequency(channel)
    }

    fn counter(&self, channel: u32, counter: Counter) -> Result<Count> {
        self.counter(channel, counter)
    }

    fn link_errors(&self, channel: u32) -> Result<Vec<(&'static str, Result<u64>)>> {
        let errors = self.link_errors(channel)?;
        let counts = errors.counts().iter();
        Ok(counts.map(|one| (one.name, one.count.clone())).collect())
    }

    fn count_missed_events(&self, channel: u32) -> Result<()> {
        self.enable_missed_events(channel)
    }

    fn missed_events(&self, channel: u32) -> Result<u64> {
        self.missed_events(channel)
    }

    fn start_checked(&self, channel: u32, buffers: u32, expected: ImageLayout) -> Result<()> {
        phases::measure("channel-start", Some(channel), || {
            Board::start_checked(self, channel, buffers, expected)
        })
    }

    fn stop(&self, channel: u32) -> Result<()> {
        phases::measure("channel-stop", Some(channel), || Board::stop(self, channel))
    }

    fn wait_image(
        &self,
        channel: u32,
        deadline: Instant,
        period: Duration,
    ) -> Result<Option<Image<'_>>> {
        match self.wait_image_with_cadence(channel, deadline, period)? {
            Wait::Image(image) => Ok(Some(image)),
            Wait::TimedOut => Ok(None),
            Wait::Stopped => Err(Error::NotAcquiring { channel }),
        }
    }

    fn waiting(&self, channel: u32) -> Result<u64> {
        self.waiting(channel)
    }

    fn lost(&self, channel: u32) -> Result<u64> {
        self.lost(channel)
    }

    fn close(self) -> Result<()> {
        phases::measure("board-close", None, || Board::close(self))
    }
}

impl GrabbedImage for Image<'_> {
    fn frame(&self) -> Frame {
        self.frame()
    }

    fn raw(&self) -> &[u8] {
        self.raw()
    }

    fn release(self) -> Result<()> {
        self.release()
    }
}
