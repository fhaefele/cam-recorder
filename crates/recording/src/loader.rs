//! Reading values with the size known before the value.

use crate::{
    budget::{MAX_VALUE_BYTES, MetadataUse},
    container::{Container, Dataset, Element, Place, Storage, Unreadable, WRONG_SIZE, product},
    contents::Counts,
    findings::{Findings, Impact},
    layout::{Column, DICTIONARY, Group},
    value::{Attributes, Value, booleans, decode, numbers, texts, unsupported},
};
use std::collections::HashSet;

/// Rows of a column, and frames of a recording window.
pub(crate) const MAX_ROWS: u64 = 100_000;
const MAX_ATTRIBUTES: usize = 128;
const MAX_ATTRIBUTE_ELEMENTS: u64 = 1024;
const MAX_STATUS_BYTES: usize = 64;

type Result<T> = std::result::Result<T, Unreadable>;

impl Column {
    fn max_rows(self) -> u64 {
        match self {
            Self::DictionaryTexts => MAX_VALUE_BYTES,
            _ => MAX_ROWS,
        }
    }

    fn matches(self, element: &Element) -> bool {
        match element {
            Element::Unsigned { bytes } => match self {
                Self::DictionaryTexts => *bytes == 1,
                Self::Dictionary => *bytes == 4,
                Self::U64 => *bytes == 8,
                _ => false,
            },
            Element::Signed { bytes } => self == Self::I64 && *bytes == 8,
            Element::Float { bytes } => self == Self::F64 && *bytes == 8,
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
    /// `used` is what finding the objects took.
    pub(crate) fn new(container: &'a Container, used: MetadataUse) -> Self {
        Self {
            container,
            findings: Findings::default(),
            used,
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

    pub(crate) fn attributes(&mut self, place: &str, required: &[&str]) -> Attributes {
        let mut attributes = Attributes::default();
        let names = self.container.attribute_names(place);
        let Some(mut names) = self.note(Impact::Evidence, place, names) else {
            return attributes;
        };
        if names.len() > MAX_ATTRIBUTES {
            names.truncate(MAX_ATTRIBUTES);
            let problem = "too many attributes; inspection truncated";
            self.findings.add(Impact::Evidence, place, problem);
        }
        for name in names {
            let value = attribute(self.container, place, &name);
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

    /// The attributes of a group with known names. An unknown name can be a known
    /// one that was damaged, so that its part would seem to be missing.
    pub(crate) fn known_group(&mut self, place: &str, layout: &Group) -> Attributes {
        for name in self.container.members(place).unwrap_or_default() {
            if !layout.has_member(name) {
                let problem = format!("unexpected member {name}");
                self.findings.add(Impact::Evidence, place, problem);
            }
        }
        self.known_attributes(place, layout)
    }

    pub(crate) fn known_attributes(&mut self, place: &str, layout: &Group) -> Attributes {
        let attributes = self.attributes(place, layout.required);
        for (name, _) in attributes.iter() {
            if !layout.has_attribute(name) {
                let problem = format!("unexpected attribute {name}");
                self.findings.add(Impact::Evidence, place, problem);
            }
        }
        attributes
    }

    fn reserve_values(&mut self, element: &Element, count: u64) -> Result<u64> {
        let bytes = width(element)?.saturating_mul(count);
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
                    && matches!(dataset.storage, Storage::Whole(_))
                    && column.matches(&dataset.element)
            })
            .ok_or_else(|| Unreadable(format!("{name}: unsupported or excessive metadata vector")))
            .and_then(|dataset| match &dataset.storage {
                // Other readers see zeros here, which can look like real values.
                Storage::Whole(Place::Nowhere) if dataset.shape[0] > 0 => {
                    Err(Unreadable(format!("{name}: was never written")))
                }
                Storage::Whole(Place::Wrong(problem)) => Err(Unreadable(problem.clone())),
                _ => Ok(dataset),
            })
    }

    fn stored(&mut self, dataset: &Dataset) -> Result<Vec<u8>> {
        let count = product(&dataset.shape).unwrap_or(u64::MAX);
        let bytes = self.reserve_values(&dataset.element, count)?;
        self.container.read(dataset, bytes)
    }

    pub(crate) fn unsigned(&mut self, group: &str, name: &str) -> Result<Vec<u64>> {
        let dataset = self.column(group, name, Column::U64)?;
        Ok(numbers(&self.stored(dataset)?, 8, |bits| bits))
    }

    pub(crate) fn floats(&mut self, group: &str, name: &str) -> Result<Vec<f64>> {
        let dataset = self.column(group, name, Column::F64)?;
        Ok(numbers(&self.stored(dataset)?, 8, f64::from_bits))
    }

    pub(crate) fn signed(&mut self, group: &str, name: &str) -> Result<Vec<i64>> {
        let dataset = self.column(group, name, Column::I64)?;
        Ok(numbers(&self.stored(dataset)?, 8, |bits| bits as i64))
    }

    pub(crate) fn booleans(&mut self, group: &str, name: &str) -> Result<Vec<bool>> {
        let dataset = self.column(group, name, Column::Boolean)?;
        booleans(&self.stored(dataset)?)
    }

    pub(crate) fn texts(&mut self, group: &str, name: &str) -> Result<Vec<String>> {
        let dataset = self.column(group, name, Column::Text)?;
        let Element::Text { bytes } = dataset.element else {
            return Err(unsupported("this type of text"));
        };
        texts(&self.stored(dataset)?, bytes)
    }

    /// One text that is the whole dataset.
    pub(crate) fn text(&mut self, path: &str) -> Result<String> {
        let dataset = self.container.dataset(path);
        let dataset = dataset.filter(|dataset| dataset.shape.is_empty());
        let (dataset, bytes) = match dataset.map(|found| (found, &found.element)) {
            Some((dataset, &Element::Text { bytes })) => (dataset, bytes),
            _ => return Err("expected one text of a fixed size".into()),
        };
        if let Storage::Whole(Place::Wrong(problem)) = &dataset.storage {
            return Err(Unreadable(problem.clone()));
        }
        let text = texts(&self.stored(dataset)?, bytes)?.pop();
        text.ok_or("the text is missing".into())
    }

    /// Text that is stored as codes of a dictionary.
    pub(crate) fn dictionary(&mut self, group: &str, name: &str) -> Result<DictionaryColumn> {
        let codes = self.column(group, name, Column::Dictionary)?;
        let dictionary = self.column(
            group,
            &format!("{name}{DICTIONARY}"),
            Column::DictionaryTexts,
        )?;
        let codes = numbers(&self.stored(codes)?, 4, |bits| bits as usize);
        let longest = if name == "status" {
            MAX_STATUS_BYTES
        } else {
            usize::MAX
        };
        let entries = unpack(&self.stored(dictionary)?, codes.len(), longest)
            .map_err(|problem| Unreadable(format!("{name}: {problem}")))?;
        // The recorder adds a text when a row needs it for the first time.
        let mut known = 0;
        let is_in_order = codes.iter().all(|&code| {
            known = known.max(code + 1).min(known + 1);
            code < known
        });
        if !is_in_order || known != entries.len() {
            return Err(Unreadable(format!("{name}: invalid dictionary code")));
        }
        Ok(DictionaryColumn { codes, entries })
    }
}

pub(crate) fn attribute(container: &Container, owner: &str, name: &str) -> Result<Value> {
    let attribute = container.attribute(owner, name)?;
    let count = product(&attribute.shape).unwrap_or(u64::MAX);
    if attribute.shape.len() > 1 || count > MAX_ATTRIBUTE_ELEMENTS {
        return Err("excessive recording attribute array".into());
    }
    let width = width(&attribute.element)?;
    let bytes = exactly(attribute.bytes, width.saturating_mul(count))?;
    let mut values = decode(&attribute.element, bytes)?;
    if !attribute.shape.is_empty() {
        return Ok(Value::List(values));
    }
    values.pop().ok_or("an attribute without a value".into())
}

fn width(element: &Element) -> Result<u64> {
    match element {
        Element::Unsupported(what) => Err(unsupported(what)),
        element => Ok(element.bytes().unwrap_or(u64::MAX)),
    }
}

fn exactly(stored: &[u8], bytes: u64) -> Result<&[u8]> {
    if stored.len() as u64 == bytes {
        Ok(stored)
    } else {
        Err(WRONG_SIZE.into())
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

    /// How many rows have each text. Many rows can share one long text, so the
    /// texts are not looked at row by row.
    pub(crate) fn counts(&self) -> Counts {
        let mut of_code = vec![0; self.entries.len()];
        for &code in &self.codes {
            of_code[code] += 1;
        }
        let mut counts = Counts::new();
        for (entry, count) in self.entries.iter().zip(of_code) {
            if count > 0 {
                *counts.entry(entry.clone()).or_default() += count;
            }
        }
        counts
    }
}

/// Entries are a length in four little-endian bytes and that much UTF-8. No text
/// is there twice.
fn unpack(mut packed: &[u8], rows: usize, longest: usize) -> Result<Vec<String>> {
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    while let Some((length, rest)) = packed.split_first_chunk() {
        let length = u32::from_le_bytes(*length) as usize;
        // More entries than rows cannot all be used.
        if length > longest || length > rest.len() || entries.len() == rows {
            return Err("invalid dictionary".into());
        }
        let (entry, rest) = rest.split_at(length);
        let entry = std::str::from_utf8(entry).map_err(|_| "invalid UTF-8 in dictionary")?;
        if entry.contains('\0') || !seen.insert(entry) {
            return Err("invalid dictionary".into());
        }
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
    fn dictionaries_are_refused_unless_they_fit_exactly() {
        let packed = b"\x02\0\0\0ab\0\0\0\0\x02\0\0\0\xc3\xa5";
        assert_eq!(unpack(packed, 3, 2).unwrap(), ["ab", "", "å"]);
        assert!(unpack(packed, 2, 2).is_err(), "more entries than rows");
        assert!(unpack(packed, 3, 1).is_err(), "an entry is too long");
        assert!(unpack(&packed[..packed.len() - 1], 3, 2).is_err());
        assert!(unpack(&packed[..8], 3, 2).is_err(), "a cut length");
        assert!(unpack(b"\xff\xff\xff\xff", 3, usize::MAX).is_err());
        assert!(unpack(b"\x01\0\0\0\xff", 3, 2).is_err(), "not UTF-8");
        let twice = b"\x01\0\0\0a\x01\0\0\0a";
        assert!(unpack(twice, 3, 2).is_err(), "the same text twice");
        assert!(unpack(b"\x02\0\0\0a\0", 3, 2).is_err(), "a lost character");
    }
}
