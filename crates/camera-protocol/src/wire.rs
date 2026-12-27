use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt,
    time::Duration,
};

use cam_recorder_config::{CameraReadback, CameraSettings, Hardware, Readback};
use cam_recorder_images::{FilledSlot, Grant};
use cam_recorder_model::{CameraName, PixelFormat, ReadoutRegion};

/// A value with a fixed encoding.
///
/// Numbers are little-endian. Lists and texts start with their length as `u32`,
/// and alternatives start with a number of one byte. Nothing depends on the
/// memory layout of a type.
///
/// Decoding is total. Any bytes give a value or an error, and a claimed length
/// never leads to an allocation, because elements are read one by one until the
/// bytes end. Each value has exactly one encoding.
pub trait Wire: Sized {
    fn put(self, out: &mut Vec<u8>);
    fn take(input: &mut Input<'_>) -> Result<Self, Malformed>;
    /// Adds the name of the type, and what it consists of.
    fn describe(schema: &mut Schema);
}

/// Everything that a type can contain, as a text that changes with every change of
/// a structure or an enumeration.
#[derive(Debug, Default)]
pub struct Schema {
    text: String,
    described: BTreeSet<&'static str>,
}

impl Schema {
    pub fn of<T: Wire>() -> String {
        let mut schema = Self::default();
        T::describe(&mut schema);
        schema.text
    }

    pub fn add(&mut self, text: &str) {
        self.text += text;
        self.text.push(' ');
    }

    /// Describes the parts of a type the first time that it is named.
    pub fn named(&mut self, name: &'static str, parts: impl FnOnce(&mut Self)) {
        self.add(name);
        if self.described.insert(name) {
            self.add("{");
            parts(self);
            self.add("}");
        }
    }

    /// Describes a part. The caller lets the compiler infer its type from the
    /// result, which has no value.
    pub fn part<T: Wire>(&mut self, name: &str) -> Option<T> {
        self.add(name);
        T::describe(self);
        None
    }
}

/// The part of a message that was not decoded yet.
#[derive(Debug)]
pub struct Input<'a>(&'a [u8]);

impl<'a> Input<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self(bytes)
    }

    fn array<const BYTES: usize>(&mut self) -> Result<[u8; BYTES], Malformed> {
        let (taken, rest) = self.0.split_first_chunk().ok_or(Malformed("the length"))?;
        self.0 = rest;
        Ok(*taken)
    }

    fn slice(&mut self, bytes: usize) -> Result<&'a [u8], Malformed> {
        let (taken, rest) = self
            .0
            .split_at_checked(bytes)
            .ok_or(Malformed("the length"))?;
        self.0 = rest;
        Ok(taken)
    }

    /// Decodes a value that must use all bytes.
    pub fn whole<T: Wire>(mut self) -> Result<T, Malformed> {
        let value = T::take(&mut self)?;
        if self.0.is_empty() {
            Ok(value)
        } else {
            Err(Malformed("the length"))
        }
    }
}

/// Bytes that no program of this version sends. Contains what is wrong.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Malformed(pub &'static str);

impl fmt::Display for Malformed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} of a message is wrong", self.0)
    }
}

impl Error for Malformed {}

/// Implements [`Wire`] for a structure. All fields have to be listed.
#[macro_export]
macro_rules! wire_struct {
    ($type:ty { $($field:ident),+ $(,)? }) => {
        impl $crate::Wire for $type {
            fn put(self, out: &mut Vec<u8>) {
                let Self { $($field),+ } = self;
                $($crate::Wire::put($field, out);)+
            }
            fn take(input: &mut $crate::Input<'_>) -> Result<Self, $crate::Malformed> {
                Ok(Self { $($field: $crate::Wire::take(input)?),+ })
            }
            fn describe(schema: &mut $crate::Schema) {
                schema.named(stringify!($type), |schema| {
                    $(let $field = schema.part(stringify!($field));)+
                    // Never called. It says which type each part has.
                    let _ = || Some(Self { $($field: $field?),+ });
                });
            }
        }
    };
}

/// Implements [`Wire`] for an enumeration. All alternatives have to be listed,
/// each with its own number.
#[macro_export]
macro_rules! wire_enum {
    ($type:ty { $(
        $number:literal => $variant:ident $(($($item:ident),+))? $({ $($field:ident),+ })?
    ),+ $(,)? }) => {
        impl $crate::Wire for $type {
            fn put(self, out: &mut Vec<u8>) {
                match self { $(
                    Self::$variant $(($($item),+))? $({ $($field),+ })? => {
                        out.push($number);
                        $($($crate::Wire::put($item, out);)+)?
                        $($($crate::Wire::put($field, out);)+)?
                    }
                )+ }
            }
            fn take(input: &mut $crate::Input<'_>) -> Result<Self, $crate::Malformed> {
                Ok(match <u8 as $crate::Wire>::take(input)? {
                    $($number => {
                        $($(let $item = $crate::Wire::take(input)?;)+)?
                        $($(let $field = $crate::Wire::take(input)?;)+)?
                        Self::$variant $(($($item),+))? $({ $($field),+ })?
                    })+
                    _ => return Err($crate::Malformed(stringify!($type))),
                })
            }
            fn describe(schema: &mut $crate::Schema) {
                schema.named(stringify!($type), |schema| { $({
                    schema.add(concat!($number, " ", stringify!($variant)));
                    $($(let $item = schema.part("");)+)?
                    $($(let $field = schema.part(stringify!($field));)+)?
                    // Never called. It says which type each part has.
                    let _ = || Some(Self::$variant $(($($item?),+))? $({ $($field: $field?),+ })?);
                })+ });
            }
        }
    };
}

macro_rules! wire_numbers {
    ($($number:ty),+) => { $(
        impl Wire for $number {
            fn put(self, out: &mut Vec<u8>) {
                out.extend(self.to_le_bytes());
            }
            fn take(input: &mut Input<'_>) -> Result<Self, Malformed> {
                input.array().map(Self::from_le_bytes)
            }
            fn describe(schema: &mut Schema) {
                schema.add(stringify!($number));
            }
        }
    )+ };
}
wire_numbers!(u8, u32, u64, i32, f64);

impl Wire for () {
    fn put(self, _: &mut Vec<u8>) {}
    fn take(_: &mut Input<'_>) -> Result<Self, Malformed> {
        Ok(())
    }
    fn describe(schema: &mut Schema) {
        schema.add("()");
    }
}

impl Wire for bool {
    fn put(self, out: &mut Vec<u8>) {
        out.push(self.into());
    }
    fn take(input: &mut Input<'_>) -> Result<Self, Malformed> {
        match u8::take(input)? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Malformed("a yes or no")),
        }
    }
    fn describe(schema: &mut Schema) {
        schema.add("bool");
    }
}

fn put_length(length: usize, out: &mut Vec<u8>) {
    // A longer list exceeds the size of a message, which the sender checks.
    u32::try_from(length).unwrap_or(u32::MAX).put(out);
}

impl Wire for String {
    fn put(self, out: &mut Vec<u8>) {
        put_length(self.len(), out);
        out.extend(self.into_bytes());
    }
    fn take(input: &mut Input<'_>) -> Result<Self, Malformed> {
        let bytes = u32::take(input)? as usize;
        let text = str::from_utf8(input.slice(bytes)?).map_err(|_| Malformed("a text"))?;
        Ok(text.to_owned())
    }
    fn describe(schema: &mut Schema) {
        schema.add("String");
    }
}

/// Every element must have at least one byte. Otherwise a short message could
/// claim any number of them.
impl<T: Wire> Wire for Vec<T> {
    fn put(self, out: &mut Vec<u8>) {
        put_length(self.len(), out);
        for item in self {
            item.put(out);
        }
    }
    fn take(input: &mut Input<'_>) -> Result<Self, Malformed> {
        const { assert!(size_of::<T>() > 0) };
        let count = u32::take(input)?;
        let mut items = Vec::new();
        for _ in 0..count {
            items.push(T::take(input)?);
        }
        Ok(items)
    }
    fn describe(schema: &mut Schema) {
        schema.add("Vec");
        T::describe(schema);
    }
}

impl<K: Wire + Ord, V: Wire> Wire for BTreeMap<K, V> {
    fn put(self, out: &mut Vec<u8>) {
        self.into_iter().collect::<Vec<_>>().put(out);
    }
    fn take(input: &mut Input<'_>) -> Result<Self, Malformed> {
        let entries = Vec::<(K, V)>::take(input)?;
        if entries.is_sorted_by(|(a, _), (b, _)| a < b) {
            Ok(entries.into_iter().collect())
        } else {
            Err(Malformed("the order of entries"))
        }
    }
    fn describe(schema: &mut Schema) {
        schema.add("BTreeMap");
        <(K, V)>::describe(schema);
    }
}

impl<A: Wire, B: Wire> Wire for (A, B) {
    fn put(self, out: &mut Vec<u8>) {
        self.0.put(out);
        self.1.put(out);
    }
    fn take(input: &mut Input<'_>) -> Result<Self, Malformed> {
        Ok((A::take(input)?, B::take(input)?))
    }
    fn describe(schema: &mut Schema) {
        A::describe(schema);
        B::describe(schema);
    }
}

impl<T: Wire> Wire for Box<T> {
    fn put(self, out: &mut Vec<u8>) {
        (*self).put(out);
    }
    fn take(input: &mut Input<'_>) -> Result<Self, Malformed> {
        T::take(input).map(Box::new)
    }
    fn describe(schema: &mut Schema) {
        T::describe(schema);
    }
}

impl<T: Wire> Wire for Option<T> {
    fn put(self, out: &mut Vec<u8>) {
        self.is_some().put(out);
        if let Some(value) = self {
            value.put(out);
        }
    }
    fn take(input: &mut Input<'_>) -> Result<Self, Malformed> {
        bool::take(input)?.then(|| T::take(input)).transpose()
    }
    fn describe(schema: &mut Schema) {
        schema.add("Option");
        T::describe(schema);
    }
}

impl<T: Wire, E: Wire> Wire for Result<T, E> {
    fn put(self, out: &mut Vec<u8>) {
        self.is_ok().put(out);
        match self {
            Ok(value) => value.put(out),
            Err(error) => error.put(out),
        }
    }
    fn take(input: &mut Input<'_>) -> Result<Self, Malformed> {
        Ok(if bool::take(input)? {
            Ok(T::take(input)?)
        } else {
            Err(E::take(input)?)
        })
    }
    fn describe(schema: &mut Schema) {
        schema.add("Result");
        <(T, E)>::describe(schema);
    }
}

/// In nanoseconds. Longer times become the longest one, after 584 years.
impl Wire for Duration {
    fn put(self, out: &mut Vec<u8>) {
        u64::try_from(self.as_nanos()).unwrap_or(u64::MAX).put(out);
    }
    fn take(input: &mut Input<'_>) -> Result<Self, Malformed> {
        u64::take(input).map(Duration::from_nanos)
    }
    fn describe(schema: &mut Schema) {
        schema.add("Duration");
    }
}

impl Wire for CameraName {
    fn put(self, out: &mut Vec<u8>) {
        out.push(self as u8);
    }
    fn take(input: &mut Input<'_>) -> Result<Self, Malformed> {
        let position = usize::from(u8::take(input)?);
        let name = Self::ALL.get(position).copied();
        name.ok_or(Malformed("a camera name"))
    }
    fn describe(schema: &mut Schema) {
        schema.add(&format!("CameraName {:?}", Self::ALL));
    }
}

impl Wire for PixelFormat {
    fn put(self, out: &mut Vec<u8>) {
        self.significant_bits().put(out);
    }
    fn take(input: &mut Input<'_>) -> Result<Self, Malformed> {
        let bits = u32::take(input)?;
        let mut formats = Self::ALL.into_iter();
        formats
            .find(|format| format.significant_bits() == bits)
            .ok_or(Malformed("a pixel format"))
    }
    fn describe(schema: &mut Schema) {
        schema.add(&format!("PixelFormat {:?}", Self::ALL));
    }
}

impl Wire for ReadoutRegion {
    fn put(self, out: &mut Vec<u8>) {
        for value in self.to_array() {
            value.put(out);
        }
    }
    fn take(input: &mut Input<'_>) -> Result<Self, Malformed> {
        let [x, y, width, height] = [
            u64::take(input)?,
            u64::take(input)?,
            u64::take(input)?,
            u64::take(input)?,
        ];
        Self::new(x, y, width, height).map_err(|_| Malformed("a readout region"))
    }
    fn describe(schema: &mut Schema) {
        schema.add("ReadoutRegion");
    }
}

impl Wire for Grant {
    fn put(self, out: &mut Vec<u8>) {
        out.extend(self.into_bytes());
    }
    fn take(input: &mut Input<'_>) -> Result<Self, Malformed> {
        Self::from_bytes(input.slice(Self::BYTES)?).map_err(|_| Malformed("a grant"))
    }
    fn describe(schema: &mut Schema) {
        schema.add("Grant");
    }
}

impl Wire for FilledSlot {
    fn put(self, out: &mut Vec<u8>) {
        out.extend(self.into_bytes());
    }
    fn take(input: &mut Input<'_>) -> Result<Self, Malformed> {
        Self::from_bytes(input.slice(Self::BYTES)?).map_err(|_| Malformed("a filled slot"))
    }
    fn describe(schema: &mut Schema) {
        schema.add("FilledSlot");
    }
}

wire_struct!(Hardware {
    board_serial,
    frame_rate_hz,
    pulse_width_us,
    frame_trigger_output_enabled,
});
wire_struct!(CameraSettings {
    readout_region,
    exposure_time_us,
    gain_db,
    black_level,
    gamma,
    reverse_horizontal,
    reverse_vertical,
});
wire_struct!(CameraReadback {
    pixel_format,
    settings,
});
wire_struct!(Readback {
    frame_rate_hz,
    pulse_width_us,
    cameras,
});
