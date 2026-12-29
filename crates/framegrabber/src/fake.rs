//! A frame grabber without hardware, which fails at a chosen call.

use std::{
    any::Any,
    collections::{BTreeMap, VecDeque},
    io,
    sync::{Arc, Mutex, MutexGuard},
    thread,
    time::{Duration, Instant},
};

use basler_framegrabber::{
    Camera, Count, Counter, Error, Fault, Frame, ImageLayout, Library, OpenFailure, Operation,
    OutputState, Parameter, Result, Value,
    parameter::{self as p, FrontOutput, Limits, Number, Reading, TriggerState},
};
use cam_recorder_camera_protocol::{
    BoardConnection, BoardFacts, CameraError, PciLink, TRANSFER_CLOCK_HZ,
};

use crate::{
    gpio_bank::GpioBank,
    grabber::{FrameGrabber, GrabbedImage, Installation, Readable},
};

pub const PCIE_3_X8: PciLink = PciLink {
    gigatransfers_per_s: 8.0,
    lanes: 8,
};

/// What goes wrong with one call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trouble {
    /// The call fails and changes nothing.
    Error,
    /// The board has another value than the requested one or the one before.
    OtherValue,
}

/// The state of the board, which a test sees also after the end.
#[derive(Clone)]
pub struct Fake(Arc<Mutex<State>>);

pub struct State {
    pub cameras: Vec<Camera>,
    pub clock_hz: u64,
    pub bank: GpioBank,
    /// The time that the last reading of it was given.
    pub longest_bank_read: Duration,
    pub opening_takes: Duration,
    /// `None` if the kernel does not tell it.
    pub connection: Option<BoardConnection>,
    pub open_error: Option<(Error, OutputState)>,
    /// Calls in their order, for example `write 2 Gain 1.5`.
    pub calls: Vec<String>,
    /// The number of a call, and what goes wrong with it.
    pub trouble: Option<(usize, Trouble)>,
    /// The description of each camera.
    pub xml: BTreeMap<u32, Vec<u8>>,
    /// Every call for these fails.
    pub unreadable: Vec<(u32, &'static str)>,
    values: BTreeMap<(u32, &'static str), Box<dyn Any + Send>>,
    ranges: BTreeMap<(u32, &'static str), Box<dyn Any + Send>>,
    pub last_wait: Option<(u32, Instant, Duration)>,
    pub images: BTreeMap<u32, VecDeque<Frame>>,
    /// For the next image, once.
    pub image_error: Option<Error>,
    /// Runs when starting or stopping a channel, outside the board lock.
    pub on_acquisition: Option<Arc<dyn Fn(u32) + Send + Sync>>,
    /// The channels that were started, with their buffers.
    pub acquiring: BTreeMap<u32, u32>,
    pub counts: BTreeMap<(u32, &'static str), Count>,
    /// The counters of each camera, of which `None` cannot be read. A camera that is not
    /// here does not answer.
    pub link_errors: BTreeMap<u32, Vec<(&'static str, Option<u64>)>>,
    /// Channel and actual frequency reported by the selected generator.
    pub generator_readback: Option<(u32, f64)>,
    /// The board rounds the width of the pulses to steps of this length.
    pub pulse_width_step_us: Option<f64>,
    /// The output for the pulses does not go to ground any more.
    pub trigger_output_stays: bool,
    /// From a successful opening until it is given back.
    is_open: bool,
    pub closed: bool,
}

pub fn fault(message: &str) -> Fault {
    Fault {
        operation: Operation::ReadParameter,
        library: Library::Fglib5,
        code: -7,
        message: message.to_owned(),
    }
}

pub struct Unlisted(Value);

impl From<i64> for Unlisted {
    fn from(number: i64) -> Self {
        Self(Value::Int(number))
    }
}

impl From<&str> for Unlisted {
    fn from(text: &str) -> Self {
        Self(Value::Text(text.to_owned()))
    }
}

/// [`FrontOutput::Ground`] as errors show it.
fn ground() -> Value {
    Value::Text("GND".to_owned())
}

fn not_grounded() -> Error {
    Error::Readback {
        channel: 0,
        parameter: p::FRONT_OUTPUT_0.name(),
        requested: ground(),
        actual: Value::Text("Other".to_owned()),
        tolerance: None,
    }
}

/// A value in the type that reading a parameter returns.
fn reading<T: Readable>(value: T) -> T::Reading {
    let mut value = Some(value);
    let any: &mut dyn Any = &mut value;
    if let Some(plain) = any.downcast_mut::<Option<T::Reading>>() {
        return plain.take().unwrap();
    }
    let known: Box<dyn Any> = Box::new(value.take().map(Reading::Known).unwrap());
    *known.downcast().unwrap()
}

/// Another value than this one.
fn other<R: Clone + 'static>(value: &R) -> R {
    let mut value = value.clone();
    let any: &mut dyn Any = &mut value;
    if let Some(number) = any.downcast_mut::<f64>() {
        *number = *number * 1.5 + 1.0;
    } else if let Some(number) = any.downcast_mut::<i64>() {
        *number += 16;
    } else if let Some(bits) = any.downcast_mut::<u32>() {
        *bits = !*bits;
    } else if let Some(flag) = any.downcast_mut::<bool>() {
        *flag = !*flag;
    } else if let Some(text) = any.downcast_mut::<String>() {
        text.push_str("Other");
    } else {
        fn unlisted<T: 'static>(any: &mut dyn Any) {
            if let Some(reading) = any.downcast_mut::<Reading<T>>() {
                *reading = Reading::Unlisted(Value::Text("Other".to_owned()));
            }
        }
        unlisted::<p::PixelFormat>(any);
        unlisted::<p::TriggerState>(any);
        unlisted::<p::AreaTriggerMode>(any);
        unlisted::<p::LinkTriggerSource>(any);
        unlisted::<p::StatisticsSource>(any);
        unlisted::<p::OverflowEvents>(any);
        unlisted::<p::FrontOutput>(any);
    }
    value
}

impl Fake {
    /// Cameras with these serial numbers on channels in the order of the slice.
    pub fn new(serials: &[&str]) -> Self {
        let description = br#"<RegisterDescription>
            <Enumeration Name="PixelFormat"><EnumEntry Name="Mono12"/></Enumeration>
        </RegisterDescription>"#;
        let cameras = serials.iter().enumerate().map(|(channel, serial)| Camera {
            serial: (*serial).to_owned(),
            model: "a2A2448-210cm".to_owned(),
            // The cables need not be in the order of the channels.
            port: 3 - channel as u32,
            dma: channel as u32,
        });
        let fake = Self(Arc::new(Mutex::new(State {
            cameras: cameras.collect(),
            clock_hz: TRANSFER_CLOCK_HZ,
            bank: GpioBank::REQUIRED,
            longest_bank_read: Duration::ZERO,
            opening_takes: Duration::ZERO,
            connection: Some(BoardConnection {
                current: PCIE_3_X8,
                highest: Some(PCIE_3_X8),
            }),
            open_error: None,
            calls: Vec::new(),
            trouble: None,
            xml: (0..4)
                .map(|channel| (channel, description.to_vec()))
                .collect(),
            unreadable: Vec::new(),
            values: BTreeMap::new(),
            ranges: BTreeMap::new(),
            last_wait: None,
            images: BTreeMap::new(),
            image_error: None,
            on_acquisition: None,
            acquiring: BTreeMap::new(),
            counts: BTreeMap::new(),
            link_errors: BTreeMap::new(),
            generator_readback: None,
            pulse_width_step_us: None,
            trigger_output_stays: false,
            is_open: false,
            closed: false,
        })));
        for channel in 0..4 {
            fake.put(channel, p::ACQUISITION_FRAME_RATE_ENABLE, false);
            fake.put(channel, p::RESULTING_ACQUISITION_FRAME_RATE, 260.0);
            fake.put(channel, p::RESULTING_TRANSFER_FRAME_RATE, 240.0);
            fake.put(channel, p::SENSOR_READOUT_TIME, 4_700.0);
            let link = format!("CXP12_X{}", channel + 1);
            fake.put(channel, p::LINK_CONFIGURATION_STATUS, link);
            fake.put(channel, p::TRIGGER_EXCEEDED_PERIOD_LIMITS, false);
            fake.put(channel, p::MISSING_CAMERA_FRAME_RESPONSE, channel != 0);
        }
        fake.put(0, p::FRONT_INPUTS, 0b1010);
        fake
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap()
    }

    pub fn put<T: Readable, A>(&self, channel: u32, parameter: Parameter<T, A>, value: T) {
        let value = Box::new(reading(value));
        let mut state = self.state();
        let key = state.key(channel, parameter.name());
        state.values.insert(key, value);
    }

    /// A value that the library does not know.
    pub fn put_unlisted<T, A>(
        &self,
        channel: u32,
        parameter: Parameter<T, A>,
        value: impl Into<Unlisted>,
    ) where
        T: Readable<Reading = Reading<T>>,
    {
        let value = Reading::<T>::Unlisted(value.into().0);
        let key = (channel, parameter.name());
        self.state().values.insert(key, Box::new(value));
    }

    pub fn put_range<T: Number + Send + 'static>(
        &self,
        channel: u32,
        parameter: Parameter<T>,
        (min, max, increment): (T, T, Option<T>),
    ) {
        let limits = Limits {
            min,
            max,
            increment,
        };
        let ranges = &mut self.state().ranges;
        ranges.insert((channel, parameter.name()), Box::new(limits));
    }

    pub fn get<T: Readable, A>(
        &self,
        channel: u32,
        parameter: Parameter<T, A>,
    ) -> Option<T::Reading> {
        self.state().get::<T>(channel, parameter.name())
    }

    /// Whether no output is on and the board was given back.
    pub fn is_given_back(&self) -> bool {
        let state = self.state();
        let stopped = Reading::Known(TriggerState::SyncStop);
        let ground = Reading::Known(FrontOutput::Ground);
        state.closed
            && state.acquiring.is_empty()
            && (0..4).all(|channel| {
                state.get::<TriggerState>(channel, p::TRIGGER_STATE.name()) == Some(stopped.clone())
            })
            && [p::FRONT_OUTPUT_0, p::FRONT_OUTPUT_1]
                .iter()
                .all(|output| state.get::<FrontOutput>(0, output.name()) == Some(ground.clone()))
    }

    fn open_board(&self, call: String) -> std::result::Result<Self, OpenFailure> {
        self.call(call);
        let mut state = self.state();
        thread::sleep(state.opening_takes);
        if let Some((error, outputs)) = state.open_error.clone() {
            return Err(OpenFailure { error, outputs });
        }
        state.stop_and_ground();
        state.is_open = true;
        Ok(self.clone())
    }

    /// Notes a call and returns what goes wrong with it.
    fn call(&self, call: String) -> Option<Trouble> {
        assert!(!self.state().closed, "{call} after the end");
        self.note(call)
    }

    /// The same for what does not need an open board.
    fn note(&self, call: String) -> Option<Trouble> {
        let mut state = self.state();
        state.calls.push(call);
        let number = state.calls.len() - 1;
        let trouble = state.trouble.filter(|&(at, _)| at == number);
        trouble.map(|(_, trouble)| trouble)
    }

    fn acquisition_call(&self, channel: u32, call: &str) -> Result<()> {
        let hook = self.state().on_acquisition.clone();
        if let Some(hook) = hook {
            hook(channel);
        }
        self.try_call(channel, call)
    }

    /// For calls that either work or do not.
    fn try_call(&self, channel: u32, call: &str) -> Result<()> {
        match self.call(format!("{call} {channel}")) {
            None => Ok(()),
            Some(_) => Err(Error::Driver {
                channel: Some(channel),
                fault: fault(call),
            }),
        }
    }
}

impl State {
    // Each selected stage or trigger has its own stored values.
    fn key(&self, channel: u32, name: &'static str) -> (u32, &'static str) {
        let selected = |selector, entry| {
            self.values
                .get(&(channel, selector))
                .and_then(|value| value.downcast_ref::<String>())
                .is_some_and(|value| value.as_str() == entry)
        };
        let key = match name {
            "BinningHorizontal" if selected(p::BINNING_SELECTOR.name(), "Sensor") => {
                "Sensor.BinningHorizontal"
            }
            "BinningVertical" if selected(p::BINNING_SELECTOR.name(), "Sensor") => {
                "Sensor.BinningVertical"
            }
            "TriggerDelay" if selected(p::TRIGGER_SELECTOR.name(), "FrameStart") => {
                "FrameStart.TriggerDelay"
            }
            _ => name,
        };
        (channel, key)
    }

    fn get<T: Readable>(&self, channel: u32, name: &'static str) -> Option<T::Reading> {
        let value = self.values.get(&self.key(channel, name))?;
        value.downcast_ref::<T::Reading>().cloned()
    }

    fn is_unreadable(&self, channel: u32, name: &'static str) -> bool {
        self.unreadable.contains(&(channel, name))
    }

    /// Whether this output cannot be put to ground.
    fn stays(&self, name: &str) -> bool {
        self.trigger_output_stays && name == p::FRONT_OUTPUT_0.name()
    }

    /// What the library does when it opens the board and when it closes it.
    fn stop_and_ground(&mut self) {
        for channel in 0..4 {
            let stopped = Box::new(Reading::Known(TriggerState::SyncStop));
            self.values
                .insert((channel, p::TRIGGER_STATE.name()), stopped);
        }
        for output in [p::FRONT_OUTPUT_0, p::FRONT_OUTPUT_1] {
            if self.stays(output.name()) {
                continue;
            }
            let ground = Box::new(Reading::Known(FrontOutput::Ground));
            self.values.insert((0, output.name()), ground);
        }
    }
}

impl Installation for Fake {
    type Grabber = Self;

    fn open_parallel(
        &self,
        board_serial: Option<&str>,
        cameras: &[String],
    ) -> std::result::Result<Self, OpenFailure> {
        self.open_board(format!("open parallel {board_serial:?} {cameras:?}"))
    }

    fn open_for_cleanup(&self) -> std::result::Result<Self, OpenFailure> {
        self.open_board("open for cleanup".into())
    }

    fn scan(&self) -> std::result::Result<(Self, Vec<Camera>), OpenFailure> {
        let board = self.open_board("scan".into())?;
        // No camera settings or generators are accessible through the returned board.
        let cameras = std::mem::take(&mut self.state().cameras);
        Ok((board, cameras))
    }

    fn front_gpio_bank(
        &self,
        board_index: u64,
        longest: Duration,
    ) -> std::result::Result<GpioBank, CameraError> {
        // The vendor's tool crashes too often then.
        assert!(!self.state().is_open, "the bank is read from an open board");
        self.state().longest_bank_read = longest;
        match self.note(format!("front GPIO bank {board_index}")) {
            None => Ok(self.state().bank),
            Some(_) => Err(CameraError::failed("no GPIO bank")),
        }
    }

    fn connection(&self) -> io::Result<BoardConnection> {
        let unknown = || io::Error::other("a synthetic reason");
        self.state().connection.ok_or_else(unknown)
    }
}

/// A picture whose bytes are the number of the channel.
pub struct FakeImage<'a> {
    frame: Frame,
    grabber: &'a Fake,
    channel: u32,
}

impl GrabbedImage for FakeImage<'_> {
    fn frame(&self) -> Frame {
        self.frame
    }

    fn raw(&self) -> &[u8] {
        &[[0; 6], [1; 6], [2; 6], [3; 6]][self.channel as usize]
    }

    fn release(self) -> Result<()> {
        self.grabber.try_call(self.channel, "release an image of")
    }
}

impl FrameGrabber for Fake {
    type Image<'a> = FakeImage<'a>;

    fn board(&self) -> BoardFacts {
        BoardFacts {
            serial: "00ab12".to_owned(),
            model: "imaWorx CXP-12 Quad".to_owned(),
            applet: "Acq_QuadCXP12Area".to_owned(),
            sdk_version: "5.11.10".to_owned(),
        }
    }

    fn cameras(&self) -> Vec<Camera> {
        self.state().cameras.clone()
    }

    fn read<T: Readable, A>(&self, channel: u32, parameter: Parameter<T, A>) -> Result<T::Reading> {
        let trouble = self.call(format!("read {channel} {}", parameter.name()));
        let is_unreadable = self.state().is_unreadable(channel, parameter.name());
        let value = self.get(channel, parameter).filter(|_| !is_unreadable);
        match (trouble, value) {
            (Some(Trouble::Error), _) | (_, None) => Err(Error::Unreadable {
                channel,
                parameter: parameter.name(),
                fault: fault("not readable"),
            }),
            (Some(Trouble::OtherValue), Some(value)) => Ok(other(&value)),
            (None, Some(value)) => Ok(value),
        }
    }

    fn write<T: Readable>(&self, channel: u32, parameter: Parameter<T>, value: T) -> Result<()> {
        let requested = value.value();
        let shown = match &requested {
            Value::Text(text) => text.clone(),
            Value::Float(number) => number.to_string(),
            Value::Int(number) => number.to_string(),
            Value::Bool(flag) => flag.to_string(),
        };
        let name = parameter.name();
        let trouble = self.call(format!("write {channel} {name} {shown}"));
        if trouble == Some(Trouble::Error) {
            return Err(Error::Rejected {
                channel,
                parameter: name,
                requested,
                fault: fault("refused"),
            });
        }
        if self.state().stays(name) && requested == ground() {
            return Err(not_grounded());
        }
        let mut value = reading(value);
        let any: &mut dyn Any = &mut value;
        if name == p::TRIGGER_OUTPUT_FREQUENCY.name()
            && let Some(rate) = any.downcast_mut::<f64>()
            && let Some((source, actual)) = self.state().generator_readback
            && channel == source
        {
            *rate = actual;
        }
        if name == p::PULSE_GENERATOR_WIDTH.name()
            && let Some(width) = any.downcast_mut::<f64>()
            && let Some(step) = self.state().pulse_width_step_us
        {
            *width = (*width / step).round() * step;
        }
        let actual = match trouble {
            Some(_) => other(&value),
            None => value,
        };
        let mut state = self.state();
        let key = state.key(channel, name);
        state.values.insert(key, Box::new(actual));
        match trouble {
            None => Ok(()),
            Some(_) => Err(Error::Readback {
                channel,
                parameter: name,
                requested,
                actual: Value::Text("Other".to_owned()),
                tolerance: parameter.tolerance(),
            }),
        }
    }

    fn limits<T: Number + 'static>(
        &self,
        channel: u32,
        parameter: Parameter<T>,
    ) -> Result<Limits<T>> {
        let name = parameter.name();
        let trouble = self.call(format!("limits {channel} {name}"));
        let state = self.state();
        let limits = state.ranges.get(&(channel, name));
        let limits = limits.filter(|_| !state.is_unreadable(channel, name));
        let limits = limits.and_then(|limits| limits.downcast_ref::<Limits<T>>());
        match (trouble, limits) {
            (None, Some(&limits)) => Ok(limits),
            _ => Err(Error::Unreadable {
                channel,
                parameter: name,
                fault: fault("not readable"),
            }),
        }
    }

    fn camera_xml(&self, channel: u32) -> Result<Vec<u8>> {
        self.try_call(channel, "describe")?;
        let xml = self.state().xml.get(&channel).cloned();
        xml.ok_or_else(|| Error::Driver {
            channel: Some(channel),
            fault: fault("no description"),
        })
    }

    fn clock_hz(&self, channel: u32) -> Result<u64> {
        let trouble = self.call(format!("clock {channel}"));
        let hz = self.state().clock_hz;
        match trouble {
            None => Ok(hz),
            Some(Trouble::OtherValue) => Ok(hz / 8),
            Some(Trouble::Error) => Err(Error::Driver {
                channel: Some(channel),
                fault: fault("no clock"),
            }),
        }
    }

    fn counter(&self, channel: u32, counter: Counter) -> Result<Count> {
        let count = self.state().counts.get(&(channel, counter.name())).copied();
        count.ok_or_else(|| Error::Unreadable {
            channel,
            parameter: counter.name(),
            fault: fault("not readable"),
        })
    }

    fn link_errors(&self, channel: u32) -> Result<Vec<(&'static str, Result<u64>)>> {
        let unreadable = |parameter| Error::Unreadable {
            channel,
            parameter,
            fault: fault("not readable"),
        };
        let counts = self.state().link_errors.get(&channel).cloned();
        let counts = counts.ok_or_else(|| unreadable("CxpErrorCounterSelector"))?;
        let counts = counts.into_iter();
        Ok(counts
            .map(|(name, count)| (name, count.ok_or_else(|| unreadable(name))))
            .collect())
    }

    fn count_missed_events(&self, channel: u32) -> Result<()> {
        self.try_call(channel, "count missed events of")
    }

    fn missed_events(&self, channel: u32) -> Result<u64> {
        Ok(70 + u64::from(channel))
    }

    fn start_checked(&self, channel: u32, buffers: u32, expected: ImageLayout) -> Result<()> {
        let Reading::Known(format) = self.get(channel, p::PIXEL_FORMAT).unwrap() else {
            panic!("the fake camera has no pixel format");
        };
        let actual = ImageLayout {
            width: self.get(channel, p::WIDTH).unwrap().try_into().unwrap(),
            height: self.get(channel, p::HEIGHT).unwrap().try_into().unwrap(),
            format,
        };
        if actual != expected {
            return Err(Error::LayoutMismatch {
                channel,
                expected,
                actual,
            });
        }
        self.state().acquiring.insert(channel, buffers);
        self.acquisition_call(channel, "start")
    }

    fn stop(&self, channel: u32) -> Result<()> {
        self.acquisition_call(channel, "stop")?;
        self.state().acquiring.remove(&channel);
        Ok(())
    }

    fn wait_image(
        &self,
        channel: u32,
        deadline: Instant,
        period: Duration,
    ) -> Result<Option<FakeImage<'_>>> {
        let mut state = self.state();
        state.last_wait = Some((channel, deadline, period));
        if !state.acquiring.contains_key(&channel) {
            return Err(Error::NotAcquiring { channel });
        }
        if let Some(error) = state.image_error.take() {
            return Err(error);
        }
        let frame = state.images.get_mut(&channel).and_then(VecDeque::pop_front);
        Ok(frame.map(|frame| FakeImage {
            frame,
            grabber: self,
            channel,
        }))
    }

    fn waiting(&self, channel: u32) -> Result<u64> {
        let state = self.state();
        Ok(state.images.get(&channel).map_or(0, VecDeque::len) as u64)
    }

    fn lost(&self, channel: u32) -> Result<u64> {
        Ok(30 + u64::from(channel))
    }

    fn close(self) -> Result<()> {
        let closed = self.try_call(0, "close");
        let mut state = self.state();
        state.stop_and_ground();
        state.closed = true;
        state.is_open = false;
        if state.trigger_output_stays {
            return Err(not_grounded());
        }
        drop(state);
        closed
    }
}
