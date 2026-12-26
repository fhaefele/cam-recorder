//! Reading values with the size known before the value.

use crate::{
    container::{ByteOrder, Container, Dataset, Element, Owner, Storage, Unreadable, product},
    findings::{Findings, Impact},
    value::{Attributes, Value, booleans, decode, numbers, texts, unsupported},
};

/// Rows of a column, and frames of a recording window.
pub(crate) const MAX_ROWS: u64 = 100_000;
/// One text, column or attribute.
pub(crate) const MAX_VALUE_BYTES: u64 = 4 << 20;
/// Everything that is read to describe one file.
pub(crate) const MAX_METADATA_BYTES: u64 = 64 << 20;
const MAX_ATTRIBUTES: usize = 128;
const MAX_ATTRIBUTE_ELEMENTS: u64 = 1024;
const MAX_STATUS_BYTES: usize = 64;

type Result<T> = std::result::Result<T, Unreadable>;

/// How much was read, and the first value that was too large.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MetadataUse {
    pub bytes_read: u64,
    pub exhausted: bool,
    pub first_refusal: Option<RefusedValue>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RefusedValue {
    pub requested_bytes: u64,
    pub available_bytes: u64,
}

impl MetadataUse {
    fn reserve(&mut self, bytes: u64) -> Result<()> {
        let remaining = MAX_METADATA_BYTES - self.bytes_read;
        let available_bytes = remaining.min(MAX_VALUE_BYTES);
        if bytes <= available_bytes {
            self.bytes_read += bytes;
            return Ok(());
        }
        self.first_refusal.get_or_insert(RefusedValue {
            requested_bytes: bytes,
            available_bytes,
        });
        if bytes > MAX_VALUE_BYTES {
            return Err("metadata value exceeds bounded inspection size".into());
        }
        self.exhausted = true;
        Err("metadata exceeds bounded inspection budget".into())
    }
}

/// The type of a column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Column {
    U8,
    U32,
    U64,
    I64,
    F64,
    Boolean,
    Text,
}

impl Column {
    /// Bytes are dictionaries, everything else has a value per row.
    fn max_rows(self) -> u64 {
        match self {
            Self::U8 => MAX_VALUE_BYTES,
            _ => MAX_ROWS,
        }
    }

    fn matches(self, element: &Element) -> bool {
        match element {
            Element::Unsigned { bytes, .. } => match self {
                Self::U8 => *bytes == 1,
                Self::U32 => *bytes == 4,
                Self::U64 => *bytes == 8,
                _ => false,
            },
            Element::Signed { bytes, .. } => self == Self::I64 && *bytes == 8,
            Element::Float { bytes, .. } => self == Self::F64 && *bytes == 8,
            Element::Boolean => self == Self::Boolean,
            Element::Text { .. } => self == Self::Text,
            Element::Unsupported(_) => false,
        }
    }
}

/// Reads metadata and collects what is wrong with it. A problem costs the value
/// that has it, and nothing else.
pub(crate) struct Loader<'a> {
    pub(crate) container: &'a Container,
    pub(crate) findings: Findings,
    pub(crate) used: MetadataUse,
}

impl<'a> Loader<'a> {
    pub(crate) fn new(container: &'a Container) -> Self {
        Self {
            container,
            findings: Findings::default(),
            used: MetadataUse::default(),
        }
    }

    pub(crate) fn note<T>(&mut self, impact: Impact, place: &str, result: Result<T>) -> Option<T> {
        result
            .map_err(|problem| self.findings.add(impact, place, problem))
            .ok()
    }

    /// The path of a group. `missing` says what it means if there is none.
    pub(crate) fn group(
        &mut self,
        parent: &str,
        name: &str,
        missing: Option<Impact>,
    ) -> Option<String> {
        let path = format!("{parent}/{name}");
        if self.container.members(&path).is_some() {
            return Some(path);
        }
        if self.container.contains(&path) {
            let impact = missing.unwrap_or(Impact::Evidence);
            self.findings.add(impact, &path, "expected a group");
        } else if let Some(impact) = missing {
            let problem = format!("missing required group {name}");
            self.findings.add(impact, parent, problem);
        }
        None
    }

    pub(crate) fn attributes(&mut self, owner: Owner, required: &[&str]) -> Attributes {
        let mut attributes = Attributes::default();
        let (Owner::Group(place) | Owner::Dataset(place)) = owner;
        let names = self.container.attribute_names(owner);
        let Some(mut names) = self.note(Impact::Evidence, place, names) else {
            return attributes;
        };
        if names.len() > MAX_ATTRIBUTES {
            names.truncate(MAX_ATTRIBUTES);
            let problem = "too many attributes; inspection truncated";
            self.findings.add(Impact::Evidence, place, problem);
        }
        for name in names {
            let value = self.attribute(owner, &name);
            let place = format!("{place}/@{name}");
            attributes.insert(name, self.note(Impact::Evidence, &place, value));
        }
        for name in required {
            if !attributes.contains(name) {
                let problem = format!("missing required attribute {name}");
                self.findings.add(Impact::Evidence, place, problem);
            }
        }
        attributes
    }

    pub(crate) fn attribute(&mut self, owner: Owner, name: &str) -> Result<Value> {
        let attribute = self.container.attribute(owner, name)?;
        let count = product(&attribute.shape).unwrap_or(u64::MAX);
        if attribute.shape.len() > 1 || count > MAX_ATTRIBUTE_ELEMENTS {
            return Err("excessive recording attribute array".into());
        }
        let bytes = self.reserve_values(&attribute.element, count)?;
        let stored = attribute.read()?;
        let mut values = decode(&attribute.element, exactly(&stored, bytes)?)?;
        if !attribute.shape.is_empty() {
            return Ok(Value::List(values));
        }
        values.pop().ok_or("an attribute without a value".into())
    }

    fn reserve_values(&mut self, element: &Element, count: u64) -> Result<u64> {
        let width = match element {
            Element::Unsupported(what) => return Err(unsupported(what)),
            element => element.bytes().unwrap_or(u64::MAX),
        };
        let bytes = width.saturating_mul(count);
        self.used.reserve(bytes)?;
        Ok(bytes)
    }

    /// A column with the right type and a possible number of rows.
    pub(crate) fn column(&self, group: &str, name: &str, column: Column) -> Result<&'a Dataset> {
        let path = format!("{group}/{name}");
        if !self.container.contains(&path) {
            return Err(Unreadable(format!("missing required dataset {name}")));
        }
        self.container
            .dataset(&path)
            .filter(|dataset| {
                dataset.shape.len() == 1
                    && dataset.shape[0] <= column.max_rows()
                    && dataset.storage == Storage::Whole
                    && column.matches(&dataset.element)
            })
            .ok_or_else(|| Unreadable(format!("{name}: unsupported or excessive metadata vector")))
    }

    fn stored(&mut self, dataset: &Dataset) -> Result<Vec<u8>> {
        let count = product(&dataset.shape).unwrap_or(u64::MAX);
        let bytes = self.reserve_values(&dataset.element, count)?;
        let stored = self.container.read(dataset)?;
        exactly(&stored, bytes)?;
        Ok(stored)
    }

    pub(crate) fn unsigned(&mut self, group: &str, name: &str) -> Result<Vec<u64>> {
        let dataset = self.column(group, name, Column::U64)?;
        let order = byte_order(&dataset.element);
        Ok(numbers(&self.stored(dataset)?, 8, order, |bits| bits))
    }

    pub(crate) fn floats(&mut self, group: &str, name: &str) -> Result<Vec<f64>> {
        let dataset = self.column(group, name, Column::F64)?;
        let order = byte_order(&dataset.element);
        Ok(numbers(&self.stored(dataset)?, 8, order, f64::from_bits))
    }

    pub(crate) fn booleans(&mut self, group: &str, name: &str) -> Result<Vec<bool>> {
        let dataset = self.column(group, name, Column::Boolean)?;
        booleans(&self.stored(dataset)?)
    }

    pub(crate) fn texts(&mut self, group: &str, name: &str) -> Result<Vec<String>> {
        let dataset = self.column(group, name, Column::Text)?;
        let Element::Text { bytes, padding } = dataset.element else {
            return Err(unsupported("this type of text"));
        };
        texts(&self.stored(dataset)?, bytes, padding)
    }

    /// One text that is the whole dataset.
    pub(crate) fn text(&mut self, path: &str) -> Result<String> {
        let dataset = self
            .container
            .dataset(path)
            .filter(|dataset| dataset.shape.is_empty() && dataset.storage == Storage::Whole);
        let Some(
            dataset @ Dataset {
                element: Element::Text { bytes, padding },
                ..
            },
        ) = dataset
        else {
            return Err("expected one text of a fixed size".into());
        };
        let text = texts(&self.stored(dataset)?, *bytes, *padding)?.pop();
        text.ok_or("the text is missing".into())
    }

    /// Text that is stored as codes of a dictionary.
    pub(crate) fn dictionary(&mut self, group: &str, name: &str) -> Result<DictionaryColumn> {
        let codes = self.column(group, name, Column::U32)?;
        let dictionary = self.column(group, &format!("{name}_dictionary"), Column::U8)?;
        let order = byte_order(&codes.element);
        let codes = numbers(&self.stored(codes)?, 4, order, |bits| bits as usize);
        let longest = if name == "status" {
            MAX_STATUS_BYTES
        } else {
            usize::MAX
        };
        let entries = unpack(&self.stored(dictionary)?, codes.len(), longest)
            .map_err(|problem| Unreadable(format!("{name}: {problem}")))?;
        if codes.iter().any(|&code| code >= entries.len()) {
            return Err(Unreadable(format!("{name}: invalid dictionary code")));
        }
        Ok(DictionaryColumn { codes, entries })
    }
}

fn exactly(stored: &[u8], bytes: u64) -> Result<&[u8]> {
    if stored.len() as u64 == bytes {
        Ok(stored)
    } else {
        Err("the stored value does not have its declared size".into())
    }
}

fn byte_order(element: &Element) -> ByteOrder {
    match element {
        Element::Unsigned { order, .. }
        | Element::Signed { order, .. }
        | Element::Float { order, .. } => *order,
        _ => ByteOrder::Little,
    }
}

/// One text per row. Each different text is kept once.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct DictionaryColumn {
    codes: Vec<usize>,
    entries: Vec<String>,
}

impl DictionaryColumn {
    pub(crate) fn len(&self) -> usize {
        self.codes.len()
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &str> {
        self.codes.iter().map(|&code| self.entries[code].as_str())
    }
}

/// Entries are a length in four little-endian bytes and that much UTF-8.
fn unpack(mut packed: &[u8], rows: usize, longest: usize) -> Result<Vec<String>> {
    let mut entries = Vec::new();
    while let Some((length, rest)) = packed.split_first_chunk() {
        let length = u32::from_le_bytes(*length) as usize;
        // More entries than rows cannot all be used.
        if length > longest || length > rest.len() || entries.len() == rows {
            return Err("invalid dictionary".into());
        }
        let (entry, rest) = rest.split_at(length);
        let entry = std::str::from_utf8(entry).map_err(|_| "invalid UTF-8 in dictionary")?;
        entries.push(entry.to_owned());
        packed = rest;
    }
    if packed.is_empty() {
        Ok(entries)
    } else {
        Err("invalid dictionary".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_that_is_too_large_costs_nothing_and_is_remembered() {
        let mut used = MetadataUse::default();
        assert!(used.reserve(MAX_VALUE_BYTES + 1).is_err());
        assert!(!used.exhausted);
        for _ in 0..16 {
            used.reserve(MAX_VALUE_BYTES).unwrap();
        }
        assert!(used.reserve(1).is_err());
        assert_eq!(
            used,
            MetadataUse {
                bytes_read: MAX_METADATA_BYTES,
                exhausted: true,
                first_refusal: Some(RefusedValue {
                    requested_bytes: MAX_VALUE_BYTES + 1,
                    available_bytes: MAX_VALUE_BYTES,
                }),
            }
        );
    }

    #[test]
    fn dictionaries_are_refused_unless_they_fit_exactly() {
        let packed = b"\x02\0\0\0ab\0\0\0\0\x02\0\0\0\xc3\xa5";
        assert_eq!(unpack(packed, 3, 2).unwrap(), ["ab", "", "å"]);
        assert!(unpack(packed, 2, 2).is_err(), "more entries than rows");
        assert!(unpack(packed, 3, 1).is_err(), "an entry is too long");
        assert!(unpack(&packed[..packed.len() - 1], 3, 2).is_err());
        assert!(unpack(&packed[..8], 3, 2).is_err(), "a cut length");
        assert!(unpack(b"\xff\xff\xff\xff", 3, usize::MAX).is_err());
        assert!(unpack(b"\x01\0\0\0\xff", 3, 2).is_err(), "not UTF-8");
    }
}
