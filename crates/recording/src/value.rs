//! Values that a file stores beside its images.

use crate::container::{Element, Unreadable};
use std::collections::BTreeMap;

const ZEROS: &str = "a text has zeros where its characters should be";

/// The value of an attribute.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Boolean(bool),
    /// Wide enough for all signed and unsigned 64-bit numbers and for the few
    /// counters that are stored as text because they need more.
    Integer(i128),
    Float(f64),
    Text(String),
    List(Vec<Value>),
}

impl Value {
    /// Whether a value in stored JSON is the same.
    pub(crate) fn is(&self, json: &serde_json::Value) -> bool {
        match self {
            Self::Boolean(value) => json.as_bool() == Some(*value),
            Self::Integer(value) => match json.as_i64() {
                Some(json) => i128::from(json) == *value,
                None => json.as_f64() == Some(*value as f64),
            },
            Self::Float(value) => json.as_f64() == Some(*value),
            Self::Text(value) => json.as_str() == Some(value),
            Self::List(values) => json.as_array().is_some_and(|json| {
                json.len() == values.len() && values.iter().zip(json).all(|(v, json)| v.is(json))
            }),
        }
    }
}

/// The attributes of one group, by name.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Attributes(BTreeMap<String, Option<Value>>);

impl Attributes {
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.0.get(name)?.as_ref()
    }

    /// Whether the file has the attribute, even if its value is not readable.
    pub fn contains(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }

    pub fn boolean(&self, name: &str) -> Option<bool> {
        match self.get(name)? {
            Value::Boolean(value) => Some(*value),
            _ => None,
        }
    }

    pub fn integer(&self, name: &str) -> Option<i128> {
        match self.get(name)? {
            Value::Integer(value) => Some(*value),
            _ => None,
        }
    }

    /// Any number, also one that is stored as an integer.
    pub fn number(&self, name: &str) -> Option<f64> {
        match self.get(name)? {
            Value::Integer(value) => Some(*value as f64),
            Value::Float(value) => Some(*value),
            _ => None,
        }
    }

    pub fn text(&self, name: &str) -> Option<&str> {
        match self.get(name)? {
            Value::Text(value) => Some(value),
            _ => None,
        }
    }

    /// A list of `N` integers.
    pub fn integers<const N: usize>(&self, name: &str) -> Option<[i128; N]> {
        let Value::List(values) = self.get(name)? else {
            return None;
        };
        let integers: Option<Vec<i128>> = values
            .iter()
            .map(|value| match value {
                Value::Integer(value) => Some(*value),
                _ => None,
            })
            .collect();
        integers?.try_into().ok()
    }

    /// All attributes in the order of their names. Unreadable ones have no
    /// value.
    pub fn iter(&self) -> impl Iterator<Item = (&str, Option<&Value>)> {
        self.0
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_ref()))
    }

    pub(crate) fn insert(&mut self, name: String, value: Option<Value>) {
        self.0.insert(name, value);
    }

    /// The outer `None` is a missing attribute, the inner one an unreadable
    /// value.
    pub(crate) fn remove(&mut self, name: &str) -> Option<Option<Value>> {
        self.0.remove(name)
    }
}

/// Decodes `bytes`, which hold values of type `element` without gaps.
pub(crate) fn decode(element: &Element, bytes: &[u8]) -> Result<Vec<Value>, Unreadable> {
    Ok(match *element {
        Element::Signed { bytes: 8 } => {
            numbers(bytes, 8, |bits| Value::Integer((bits as i64).into()))
        }
        // The recorder takes this type only for numbers that need it. For others,
        // it is a negative number that lost its sign.
        Element::Unsigned { bytes: 8 } => numbers(bytes, 8, |bits| {
            (bits > i64::MAX as u64).then(|| Value::Integer(bits.into()))
        })
        .into_iter()
        .collect::<Option<_>>()
        .ok_or_else(|| unsupported("such small numbers without a sign"))?,
        Element::Float { bytes: 8 } => numbers(bytes, 8, |bits| Value::Float(f64::from_bits(bits))),
        Element::Boolean => booleans(bytes)?.into_iter().map(Value::Boolean).collect(),
        Element::Text { bytes: width } => {
            let texts = texts(bytes, width)?.into_iter();
            texts.map(Value::Text).collect()
        }
        Element::Unsupported(ref what) => return Err(unsupported(what)),
        _ => return Err(unsupported("such short numbers")),
    })
}

pub(crate) fn unsupported(what: &str) -> Unreadable {
    Unreadable(format!("recordings do not contain {what}"))
}

/// Numbers of one to eight bytes as the low bits of a `u64`.
pub(crate) fn numbers<T>(bytes: &[u8], width: u8, convert: impl Fn(u64) -> T) -> Vec<T> {
    let join = |bits: u64, &byte: &u8| bits << 8 | u64::from(byte);
    let numbers = bytes.chunks_exact(width.into());
    let numbers = numbers.map(|number| number.iter().rev().fold(0, join));
    numbers.map(convert).collect()
}

pub(crate) fn booleans(bytes: &[u8]) -> Result<Vec<bool>, Unreadable> {
    bytes
        .iter()
        .map(|byte| match byte {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err("a Boolean that is neither false nor true".into()),
        })
        .collect()
}

/// The recorder gives texts as many bytes as the longest of them has, or one if
/// all are empty. So damage that leaves zeros shows, except in one of the shorter
/// texts at its end.
pub(crate) fn texts(bytes: &[u8], width: u32) -> Result<Vec<String>, Unreadable> {
    let mut longest = 0;
    let texts = bytes.chunks_exact(width as usize).map(|text| {
        let last = text.iter().rposition(|&byte| byte != 0);
        let text = &text[..last.map_or(0, |last| last + 1)];
        longest = longest.max(text.len());
        if text.contains(&0) {
            return Err(ZEROS.into());
        }
        let text = std::str::from_utf8(text).map_err(|_| "text that is not UTF-8")?;
        Ok(text.to_owned())
    });
    let texts: Vec<_> = texts.collect::<Result<_, Unreadable>>()?;
    if !texts.is_empty() && longest.max(1) != width as usize {
        return Err(ZEROS.into());
    }
    Ok(texts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_have_the_type_that_the_recorder_takes_for_them() {
        let signed = Element::Signed { bytes: 8 };
        let unsigned = Element::Unsigned { bytes: 8 };
        for number in [-2_i64, 0, 0x0102, i64::MAX, i64::MIN] {
            let value = decode(&signed, &number.to_le_bytes()).unwrap();
            assert_eq!(value, [Value::Integer(number.into())]);
        }
        for number in [1 << 63, u64::MAX] {
            let value = decode(&unsigned, &number.to_le_bytes()).unwrap();
            assert_eq!(value, [Value::Integer(number.into())]);
        }
        assert!(decode(&unsigned, &(i64::MAX as u64).to_le_bytes()).is_err());
        assert!(decode(&Element::Signed { bytes: 4 }, &[0; 4]).is_err());
        assert!(decode(&Element::Float { bytes: 4 }, &[0; 4]).is_err());
        let value = decode(&Element::Float { bytes: 8 }, &(-2.5_f64).to_le_bytes());
        assert_eq!(value.unwrap(), [Value::Float(-2.5)]);
    }

    #[test]
    fn the_longest_text_has_all_bytes_and_none_has_a_zero_inside() {
        assert_eq!(texts(b"abc\0b\0\0\0", 4).unwrap_err().0, ZEROS);
        assert_eq!(texts(b"ab\0\0abcd\0\0\0\0", 4).unwrap(), ["ab", "abcd", ""]);
        assert_eq!(texts(b"\0\0", 1).unwrap(), ["", ""]);
        assert_eq!(texts(b"", 7).unwrap(), [""; 0]);
        assert_eq!(texts(b"\0\0", 2).unwrap_err().0, ZEROS);
        assert_eq!(texts(b"a\0cd", 4).unwrap_err().0, ZEROS);
        assert!(texts(b"\xffabc", 4).is_err());
        assert!(booleans(&[0, 1, 2]).is_err());
    }
}
