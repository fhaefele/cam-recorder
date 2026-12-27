//! Values as they are in the file, read without the C library.

use std::{collections::BTreeSet, path::Path};

use rust_hdf5::{ByteOrder::LittleEndian, DatatypeMessage, H5Dataset, H5File};

use super::differs;
use crate::Failure;

/// What an attribute has to be.
#[derive(Clone, Copy, Debug)]
pub(super) enum Expected<'a> {
    Integer(i128),
    Integers(&'a [i128]),
    Real(f64),
    Boolean(bool),
    Text(&'a str),
}

/// A number that a dataset stores in rows.
pub(super) trait Number: Copy + PartialEq {
    const BYTES: usize;
    fn is_stored_as(kind: &DatatypeMessage) -> bool;
    fn decode(bytes: &[u8]) -> Self;
}

macro_rules! number {
    ($type:ty, $signed:literal) => {
        impl Number for $type {
            const BYTES: usize = size_of::<Self>();

            fn is_stored_as(kind: &DatatypeMessage) -> bool {
                matches!(kind, DatatypeMessage::FixedPoint {
                    size,
                    byte_order: LittleEndian,
                    signed: $signed,
                    bit_offset: 0,
                    bit_precision,
                    ..
                } if *size as usize == Self::BYTES && *bit_precision as usize == 8 * Self::BYTES)
            }

            fn decode(bytes: &[u8]) -> Self {
                let mut number = [0; Self::BYTES];
                number.copy_from_slice(bytes);
                Self::from_le_bytes(number)
            }
        }
    };
}
number!(u8, false);
number!(u32, false);
number!(u64, false);
number!(i64, true);

/// A float that equals another only if all bits do, so that a missing value
/// equals a missing value.
#[derive(Clone, Copy, PartialEq)]
pub(super) struct Bits(u64);

impl From<f64> for Bits {
    fn from(value: f64) -> Self {
        Self(value.to_bits())
    }
}

impl Number for Bits {
    const BYTES: usize = 8;

    fn is_stored_as(kind: &DatatypeMessage) -> bool {
        // Position and size of the parts of an IEEE 754 double.
        matches!(
            kind,
            DatatypeMessage::FloatingPoint {
                size: 8,
                byte_order: LittleEndian,
                sign_location: 63,
                bit_offset: 0,
                bit_precision: 64,
                exponent_location: 52,
                exponent_size: 11,
                mantissa_location: 0,
                mantissa_size: 52,
                exponent_bias: 1023,
                ..
            }
        )
    }

    fn decode(bytes: &[u8]) -> Self {
        Self(u64::decode(bytes))
    }
}

/// A Boolean, or neither value for a byte that is no Boolean.
#[derive(Clone, Copy, PartialEq)]
pub(super) struct Flag(u8);

impl From<bool> for Flag {
    fn from(value: bool) -> Self {
        Self(value.into())
    }
}

impl Number for Flag {
    const BYTES: usize = 1;

    fn is_stored_as(kind: &DatatypeMessage) -> bool {
        let DatatypeMessage::Enum { base, members } = kind else {
            return false;
        };
        let names = members
            .iter()
            .map(|m| (m.name.as_str(), m.value.as_slice()));
        matches!(**base, DatatypeMessage::FixedPoint { size: 1, .. })
            && names.eq([("FALSE", &[0][..]), ("TRUE", &[1])])
    }

    fn decode(bytes: &[u8]) -> Self {
        Self(bytes[0])
    }
}

/// The objects of a recording that were not compared yet.
pub(super) struct Stored {
    file: H5File,
    groups: BTreeSet<String>,
    datasets: BTreeSet<String>,
}

impl Stored {
    /// Opens a file that [`Recording`](cam_recorder_recording::Recording) has
    /// accepted, so it has no loops and leads to no other file.
    pub fn open(path: &Path) -> Result<Self, Failure> {
        let mut stored = Self {
            file: H5File::options().no_locking().open(path)?,
            groups: BTreeSet::new(),
            datasets: BTreeSet::new(),
        };
        let mut pending = vec![String::new()];
        while let Some(path) = pending.pop() {
            let mut group = stored.file.root_group();
            if !path.is_empty() {
                group = group.group(&path)?;
            }
            let child = |name| format!("{path}/{name}");
            stored
                .datasets
                .extend(group.dataset_names()?.into_iter().map(child));
            let groups = group.group_names()?;
            pending.extend(groups.into_iter().map(child));
            stored.groups.insert(path);
        }
        Ok(stored)
    }

    /// Fails if the file has an object that was never asked for.
    pub fn finish(self) -> Result<(), Failure> {
        let mut unknown = self.groups.iter().chain(&self.datasets);
        match unknown.next() {
            None => Ok(()),
            Some(path) => Err(format!("{path:?} does not belong into a recording").into()),
        }
    }

    /// Compares a group with all of its attributes.
    pub fn group(&mut self, path: &str, expected: &[(&str, Expected)]) -> Result<(), Failure> {
        if !self.groups.remove(path) {
            return Err(format!("{path} is missing").into());
        }
        let mut group = self.file.root_group();
        if !path.is_empty() {
            group = group.group(path)?;
        }
        let names = group.attr_names()?;
        self.attributes(path, names, |name| group.attr(name), expected)
    }

    fn attributes(
        &self,
        path: &str,
        names: Vec<String>,
        open: impl Fn(&str) -> rust_hdf5::Result<rust_hdf5::H5Attribute>,
        expected: &[(&str, Expected)],
    ) -> Result<(), Failure> {
        for name in &names {
            if !expected.iter().any(|(expected, _)| expected == name) {
                return Err(format!("{path} has an unknown attribute {name}").into());
            }
        }
        for (name, expected) in expected {
            let place = format!("the attribute {name} of {path}");
            if !names.iter().any(|stored| stored == name) {
                return Err(format!("{place} is missing").into());
            }
            let attribute = open(name)?;
            let (kind, shape) = (attribute.datatype()?, attribute.shape()?);
            if attribute.is_null()? || !expected.is_stored(&kind, &shape, &attribute.read_raw()?) {
                return Err(differs(place));
            }
        }
        Ok(())
    }

    fn dataset(&mut self, path: &str) -> Result<H5Dataset, Failure> {
        if !self.datasets.remove(path) {
            return Err(format!("{path} is missing").into());
        }
        Ok(self.file.dataset(path)?)
    }

    /// Compares a dataset that has no attributes.
    fn plain_dataset(&mut self, path: &str) -> Result<H5Dataset, Failure> {
        let dataset = self.dataset(path)?;
        self.attributes(path, dataset.attr_names()?, |name| dataset.attr(name), &[])?;
        Ok(dataset)
    }

    /// The images are compared elsewhere.
    pub fn images(&mut self, path: &str) -> Result<(), Failure> {
        self.plain_dataset(path).map(drop)
    }

    pub fn numbers<T: Number>(
        &mut self,
        path: &str,
        expected: impl ExactSizeIterator<Item = T>,
    ) -> Result<(), Failure> {
        let dataset = self.plain_dataset(path)?;
        compare_numbers(path, &dataset, expected)
    }

    /// The same for a dataset with attributes.
    pub fn numbers_with<T: Number>(
        &mut self,
        path: &str,
        expected: impl ExactSizeIterator<Item = T>,
        attributes: &[(&str, Expected)],
    ) -> Result<(), Failure> {
        let dataset = self.dataset(path)?;
        let names = dataset.attr_names()?;
        self.attributes(path, names, |name| dataset.attr(name), attributes)?;
        compare_numbers(path, &dataset, expected)
    }

    /// A column in which every text takes as many bytes as the longest one.
    pub fn texts<'a>(
        &mut self,
        path: &str,
        expected: impl ExactSizeIterator<Item = &'a str>,
    ) -> Result<(), Failure> {
        let shape = [expected.len() as u64];
        self.fixed_texts(path, &shape, expected)
    }

    /// A dataset that is a single text.
    pub fn text(&mut self, path: &str, expected: &str) -> Result<(), Failure> {
        self.fixed_texts(path, &[], [expected].into_iter())
    }

    fn fixed_texts<'a>(
        &mut self,
        path: &str,
        shape: &[u64],
        expected: impl Iterator<Item = &'a str>,
    ) -> Result<(), Failure> {
        let dataset = self.plain_dataset(path)?;
        let kind = dataset.datatype()?;
        let DatatypeMessage::FixedString { size: 1.., .. } = kind else {
            return Err(differs(path));
        };
        let width = dataset.element_size();
        if dataset.shape()? != shape {
            return Err(differs(path));
        }
        let bytes = dataset.read_raw_bytes()?;
        let mut longest = 1;
        let expected = expected.inspect(|text| longest = longest.max(text.len()));
        let rows = bytes.chunks_exact(width).map(without_padding);
        if rows.eq(expected.map(str::as_bytes)) && width == longest {
            Ok(())
        } else {
            Err(differs(path))
        }
    }

    /// A column of numbers of texts, and next to it the different texts.
    pub fn dictionary<'a>(
        &mut self,
        path: &str,
        expected: impl ExactSizeIterator<Item = &'a str>,
    ) -> Result<(), Failure> {
        let entries = format!("{path}_dictionary");
        let entries = self.plain_dataset(&entries)?;
        let codes = self.plain_dataset(path)?;
        if !u8::is_stored_as(&entries.datatype()?)
            || !u32::is_stored_as(&codes.datatype()?)
            || codes.shape()? != [expected.len() as u64]
        {
            return Err(differs(path));
        }
        let entries = entries.read_raw_bytes()?;
        let entries = split_entries(&entries).ok_or_else(|| differs(path))?;
        let codes = codes.read_raw_bytes()?;
        let rows = codes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|code| entries.get(u32::decode(code) as usize).copied());
        if rows.eq(expected.map(|text| Some(text.as_bytes()))) {
            Ok(())
        } else {
            Err(differs(path))
        }
    }
}

fn compare_numbers<T: Number>(
    path: &str,
    dataset: &H5Dataset,
    expected: impl ExactSizeIterator<Item = T>,
) -> Result<(), Failure> {
    if T::is_stored_as(&dataset.datatype()?) && dataset.shape()? == [expected.len() as u64] {
        let bytes = dataset.read_raw_bytes()?;
        if bytes.chunks_exact(T::BYTES).map(T::decode).eq(expected) {
            return Ok(());
        }
    }
    Err(differs(path))
}

/// Texts with their length in four bytes in front of each.
fn split_entries(mut bytes: &[u8]) -> Option<Vec<&[u8]>> {
    let mut entries = Vec::new();
    while !bytes.is_empty() {
        let (length, rest) = bytes.split_first_chunk::<4>()?;
        let (entry, rest) = rest.split_at_checked(u32::from_le_bytes(*length) as usize)?;
        entries.push(entry);
        bytes = rest;
    }
    Some(entries)
}

fn without_padding(text: &[u8]) -> &[u8] {
    let end = text.iter().rposition(|&byte| byte != 0);
    &text[..end.map_or(0, |last| last + 1)]
}

impl Expected<'_> {
    fn is_stored(&self, kind: &DatatypeMessage, shape: &[u64], bytes: &[u8]) -> bool {
        let is_one = |bytes_of_one: usize| shape.is_empty() && bytes.len() == bytes_of_one;
        let is_integers = |values: &[i128]| {
            i64::is_stored_as(kind)
                && bytes.len() == 8 * values.len()
                && bytes
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|b| i128::from(i64::decode(b)))
                    .eq(values.iter().copied())
        };
        match *self {
            Self::Integer(value) => shape.is_empty() && is_integers(&[value]),
            Self::Integers(values) => shape == [values.len() as u64] && is_integers(values),
            Self::Real(value) => {
                Bits::is_stored_as(kind) && is_one(8) && Bits::decode(bytes) == value.into()
            }
            Self::Boolean(value) => {
                Flag::is_stored_as(kind) && is_one(1) && Flag::decode(bytes) == value.into()
            }
            // An empty text has one byte, because there is no type without any.
            Self::Text(text) => {
                matches!(kind, DatatypeMessage::FixedString { size, .. }
                    if *size as usize == text.len().max(1) && is_one(*size as usize))
                    && without_padding(bytes) == text.as_bytes()
            }
        }
    }
}
